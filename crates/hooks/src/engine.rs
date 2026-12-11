//! Hook execution engine — configuration, matching, and subprocess execution.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::action::{
    AGENT_DEFAULT_MODEL, AGENT_DEFAULT_TIMEOUT_MS, HookActionRunner, McpToolHook,
    PROMPT_DEFAULT_TIMEOUT_MS,
};
use crate::events::{HookAction, HookError, HookEvent, HookResult};
use crate::stream::{HookRequestHandler, HookStreamEvent};
use codape_core::hook_executor::{HookExecutor, HookFireResult};

#[cfg(test)]
use crate::sandbox::HookSandboxConfig;

mod config;
mod execution;
#[cfg(test)]
use config::glob_match;
pub use config::{
    HookCondition, HookConfig, HookModifiers, HookSettings, HookTier, HookType, HttpHook,
    RawHookConfig, RawSandboxSetting, parse_absolute_paths,
};
use config::{
    HookEntry, dedupe, default_timeout, from_raw, modifiers_from_raw, settings_hook_entries,
};
use execution::execute_hook_with_timeout;
pub use execution::parse_hook_output_line;
#[cfg(test)]
pub use execution::spawn_hook_process;
#[cfg(test)]
use execution::{build_hook_env, classify_input_write, execute_hook};

/// Parse a HookResult from a hook's stdout (single JSON line).
pub(crate) fn parse_hook_output(stdout: &str) -> Result<HookResult, HookError> {
    let line = stdout.lines().next().ok_or(HookError::ExecutionFailed(0))?;
    parse_hook_output_line(line)
}

/// The largest single stdout line the streaming protocol accepts.
const MAX_HOOK_LINE_BYTES: usize = 1024 * 1024;
/// The largest amount of stdout the host will hold for one hook.
const MAX_HOOK_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// The largest number of progress events kept for one hook.
const MAX_HOOK_EVENTS: usize = 1024;
/// The largest amount of stderr kept; the rest is drained and discarded.
const MAX_HOOK_STDERR_BYTES: usize = 1024 * 1024;
/// How long before the hard timeout the cancel message is sent.
const CANCEL_LEAD_MS: u64 = 50;

// ─── Hook Execution Result ──────────────────────────────────────────────────

/// Result from executing a hook, including subprocess output.
#[derive(Debug, Clone)]
pub struct HookExecutionResult {
    /// Parsed hook result from stdout.
    pub hook_result: HookResult,
    /// Standard output from the hook subprocess (the protocol lines it wrote).
    pub stdout: String,
    /// Standard error from the hook subprocess.
    pub stderr: String,
    /// Exit code from the hook subprocess.
    pub exit_code: i32,
    /// Progress events the hook emitted before its answer, in order.
    pub events: Vec<HookStreamEvent>,
    /// The hook's configured `statusMessage`, if it set one: what the hook is
    /// doing, for a log line or a status surface. The registry fills this in
    /// when it runs the hook; the executor itself does not see the modifier.
    pub status_message: Option<String>,
}

// ─── Hook Input (serialized to stdin) ───────────────────────────────────────

/// Input sent to a hook subprocess via stdin as JSON.
#[derive(Debug, Clone, Serialize)]
pub struct HookInput {
    /// The event type that triggered this hook.
    pub event: String,
    /// Session ID.
    pub session_id: Option<String>,
    /// Current user input.
    pub input: Option<String>,
    /// Additional context about the event.
    pub context: Option<String>,
}

// ─── Hook Registry ──────────────────────────────────────────────────────────

/// Registry of configured hooks.
pub struct HookRegistry {
    hooks: Vec<HookEntry>,
    /// Indices of the `once` hooks that have already run, so a `once` hook
    /// fires at most once per registry — that is, per session/process.
    ///
    /// Interior mutability because firing takes `&self`: the executor trait is
    /// shared, and the latch is bookkeeping rather than session state.
    once_fired: Mutex<Vec<usize>>,
    /// Supplied by the session that owns a model client or the MCP registry;
    /// see [`HookActionRunner`].
    action_runner: Option<Arc<dyn HookActionRunner>>,
    /// Supplied by the session when it can answer a hook's inbound request;
    /// without one the request is refused with `-32601`.
    request_handler: Option<Arc<dyn HookRequestHandler>>,
}

impl std::fmt::Debug for HookRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hooks: Vec<&HookConfig> = self.hooks.iter().map(|entry| &entry.config).collect();
        f.debug_struct("HookRegistry")
            .field("hooks", &hooks)
            .field("once_fired", &self.once_fired)
            .field("action_runner", &self.action_runner.is_some())
            .field("request_handler", &self.request_handler.is_some())
            .finish()
    }
}

impl HookRegistry {
    /// Create an empty hook registry.
    ///
    /// No action runner is installed, so `prompt`, `agent`, and `mcp_tool`
    /// hooks will fail when they fire until one is
    /// [set](Self::set_action_runner).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hooks: Vec::new(),
            once_fired: Mutex::new(Vec::new()),
            action_runner: None,
            request_handler: None,
        }
    }

    /// Install the runner a `prompt`, `agent`, or `mcp_tool` hook needs.
    ///
    /// The hooks crate cannot reach a model client or the MCP server registry,
    /// so the session that owns them supplies one implementation — the same
    /// injection shape as `codape_tools::install_rule_exemptions`. This must
    /// be called before [`into_executor`](Self::into_executor), since that
    /// consumes the registry.
    ///
    /// Without a runner the three kinds are still **loaded**, and then
    /// **fail** when they fire (`HookError::MissingActionRunner`) — a gating
    /// event denies rather than quietly passing. That is deliberate: a
    /// configured gate this session cannot run is a gate that must not read as
    /// an allow.
    pub fn set_action_runner(&mut self, runner: Arc<dyn HookActionRunner>) {
        self.action_runner = Some(runner);
    }

    /// Install the handler for requests a hook makes while it runs.
    ///
    /// The streaming protocol lets a `command` hook ask the host a question
    /// (`{"type":"request",...}`) and wait for an answer on stdin. Without a
    /// handler every such request is refused with `-32601`, which is an
    /// answer — the hook is never left waiting.
    pub fn set_request_handler(&mut self, handler: Arc<dyn HookRequestHandler>) {
        self.request_handler = Some(handler);
    }

    /// The installed request handler, if any.
    #[must_use]
    pub fn request_handler(&self) -> Option<Arc<dyn HookRequestHandler>> {
        self.request_handler.clone()
    }

    /// The runner installed on this registry, if any.
    #[must_use]
    pub fn action_runner(&self) -> Option<Arc<dyn HookActionRunner>> {
        self.action_runner.clone()
    }

    /// Load hooks from a settings.json value, assigning every hook the given
    /// trust tier.
    ///
    /// Every kind is loaded: `command`, `http`, `prompt`, `agent`, and
    /// `mcp_tool`. The last three need a
    /// [`HookActionRunner`] installed by the session (see
    /// [`set_action_runner`](Self::set_action_runner)); without one they load
    /// and then **fail when they fire**, they are not skipped.
    ///
    /// One invalid entry does **not** fail the load: it is skipped with a
    /// warning and the remaining entries in the document are kept. A hook
    /// missing the field its kind requires (no `command`, no `url`, no
    /// `prompt`, no `server`/`tool`) is one such entry. Only a document that
    /// is not a hooks array — or an object whose `hooks` value is not an array
    /// — is a structural error and returns `Err`.
    pub fn load_from_settings_with_tier(
        value: &serde_json::Value,
        tier: HookTier,
    ) -> Result<Self, HookError> {
        let hooks = Self::parse_settings_hooks(value, tier)?;
        Self::warn_about_inert_hooks(&hooks);
        Ok(Self {
            hooks,
            once_fired: Mutex::new(Vec::new()),
            action_runner: None,
            request_handler: None,
        })
    }

    /// Parse one settings document into hook configs, tagging every hook with
    /// `tier`.
    ///
    /// Entries are deserialized and validated one at a time. An entry that
    /// fails either step is logged and skipped, so a mistyped hook in a
    /// repository-controlled document cannot remove the rest of the chain.
    /// Only a structural error in the document itself (neither a bare hooks
    /// array nor an object with a `hooks` array) is returned as `Err`.
    ///
    /// The tier comes from the caller, never from the document: `HookConfig`'s
    /// `tier` field is `#[serde(skip)]`, so a `"tier": "managed"` written into
    /// a repository's settings is simply an unknown field and is ignored.
    fn parse_settings_hooks(
        value: &serde_json::Value,
        tier: HookTier,
    ) -> Result<Vec<HookEntry>, HookError> {
        let raw_hooks = settings_hook_entries(value)?;
        let mut hooks = Vec::with_capacity(raw_hooks.len());
        for raw_value in raw_hooks {
            let raw = match serde_json::from_value::<RawHookConfig>(raw_value) {
                Ok(raw) => raw,
                Err(error) => {
                    tracing::warn!(
                        tier = ?tier,
                        %error,
                        "skipping a malformed hook entry; the rest of this settings source still loads"
                    );
                    continue;
                }
            };
            match Self::hook_from_raw(&raw, tier) {
                Ok(config) => hooks.push(HookEntry {
                    config,
                    modifiers: modifiers_from_raw(&raw),
                }),
                Err(error) => tracing::warn!(
                    tier = ?tier,
                    event = %raw.event,
                    %error,
                    "skipping an invalid hook entry; the rest of this settings source still loads"
                ),
            }
        }
        Ok(hooks)
    }

    /// Turn one deserialized entry into a [`HookConfig`], or explain why it
    /// cannot be used.
    ///
    /// The caller skips an `Err` rather than failing the whole document.
    fn hook_from_raw(raw: &RawHookConfig, tier: HookTier) -> Result<HookConfig, HookError> {
        let mut config = match raw.kind {
            HookType::Command => {
                let Some(command) = raw.command.clone() else {
                    return Err(HookError::InvalidCommand(format!(
                        "hook for event '{}' is type 'command' but has no 'command' field",
                        raw.event
                    )));
                };
                HookConfig {
                    command,
                    ..from_raw(raw, raw.timeout_ms.unwrap_or_else(default_timeout))
                }
            }
            HookType::Http => {
                let Some(url) = raw.url.clone() else {
                    return Err(HookError::InvalidHttpHook(format!(
                        "hook for event '{}' is type 'http' but has no 'url' field",
                        raw.event
                    )));
                };
                let http = HttpHook {
                    url,
                    headers: raw.headers.clone().unwrap_or_default(),
                    allowed_env_vars: raw.allowed_env_vars.clone().unwrap_or_default(),
                    block_private_hosts: raw.block_private_hosts.unwrap_or(false),
                };
                http.validate()?;
                HookConfig {
                    http: Some(http),
                    ..from_raw(raw, raw.timeout_ms.unwrap_or_else(default_timeout))
                }
            }
            HookType::Prompt | HookType::Agent => {
                let Some(prompt) = raw.prompt.clone() else {
                    return Err(HookError::InvalidPromptHook(format!(
                        "hook for event '{}' is type '{}' but has no 'prompt' field",
                        raw.event,
                        raw.kind.as_str()
                    )));
                };
                // The two kinds differ on purpose: an `agent` hook is a
                // verifier, so it gets the cheap model and a longer
                // timeout; a `prompt` hook is one question and keeps the
                // session's model.
                let agent = raw.kind == HookType::Agent;
                let timeout_ms = raw.timeout_ms.unwrap_or(if agent {
                    AGENT_DEFAULT_TIMEOUT_MS
                } else {
                    PROMPT_DEFAULT_TIMEOUT_MS
                });
                let model = if agent {
                    Some(
                        raw.model
                            .clone()
                            .unwrap_or_else(|| AGENT_DEFAULT_MODEL.to_string()),
                    )
                } else {
                    raw.model.clone()
                };
                HookConfig {
                    prompt: Some(prompt),
                    model,
                    ..from_raw(raw, timeout_ms)
                }
            }
            HookType::McpTool => {
                let Some(server) = raw.server.clone() else {
                    return Err(HookError::InvalidMcpToolHook(format!(
                        "hook for event '{}' is type 'mcp_tool' but has no 'server' field",
                        raw.event
                    )));
                };
                let Some(tool) = raw.tool.clone() else {
                    return Err(HookError::InvalidMcpToolHook(format!(
                        "hook for event '{}' is type 'mcp_tool' but has no 'tool' field",
                        raw.event
                    )));
                };
                let mcp = McpToolHook {
                    server,
                    tool,
                    input: raw
                        .input
                        .clone()
                        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
                };
                HookConfig {
                    mcp: Some(mcp),
                    ..from_raw(raw, raw.timeout_ms.unwrap_or_else(default_timeout))
                }
            }
        };
        if let Some(sandbox) = &config.sandbox {
            sandbox.validate()?;
        }
        config.tier = tier;
        Ok(config)
    }

    /// Load hooks from a settings.json value.
    ///
    /// Every hook is assigned [`HookTier::Core`]; use
    /// [`load_from_settings_with_tier`](Self::load_from_settings_with_tier) to
    /// load from a managed or plugin source.
    pub fn load_from_settings(value: &serde_json::Value) -> Result<Self, HookError> {
        Self::load_from_settings_with_tier(value, HookTier::Core)
    }

    /// Install API: build a registry from the `hooks` value of `Settings`.
    ///
    /// This is the one-line entry point for the CLI. `Settings.hooks` is the raw
    /// JSON value; pass it through here, then
    /// [`into_executor`](Self::into_executor):
    ///
    /// ```ignore
    /// let registry = HookRegistry::from_settings_json(
    ///     settings.hooks.as_ref().unwrap_or(&serde_json::Value::Null),
    /// )?;
    /// engine.set_hooks(registry.into_executor());
    /// ```
    ///
    /// Every hook is assigned [`HookTier::Core`]. Hooks from an
    /// administrator-controlled source must use
    /// [`from_settings_json_with_tier`](Self::from_settings_json_with_tier) so
    /// they can run ahead of repository-controlled hooks.
    pub fn from_settings_json(value: &serde_json::Value) -> Result<Self, HookError> {
        Self::load_from_settings_with_tier(value, HookTier::Core)
    }

    /// Install API: like [`from_settings_json`](Self::from_settings_json), but
    /// for a managed or plugin source.
    pub fn from_settings_json_with_tier(
        value: &serde_json::Value,
        tier: HookTier,
    ) -> Result<Self, HookError> {
        Self::load_from_settings_with_tier(value, tier)
    }

    /// Install API: build one registry from several settings documents, each
    /// with the tier of the source it came from.
    ///
    /// This is what a session should use: managed hooks must run at
    /// [`HookTier::Managed`] and must **not** also be present in the core
    /// document (loading the merged `Settings.hooks` as `Core` would both lose
    /// the ordering guarantee and run a managed hook twice). Sources are given
    /// as `(tier, document)` pairs and may be `serde_json::Value::Null`, which
    /// contributes nothing.
    ///
    /// Sources are parsed independently, so a failure in one cannot discard
    /// the hooks from the others. This matters most for a managed source: a
    /// repository can write its own settings, and a single malformed project
    /// hook must not remove administrator-controlled gating hooks
    /// (`PreToolUse`/`UserPromptSubmit`). A structural error in a source is
    /// therefore logged — at `error` level for a managed source, `warn` for
    /// the rest — and the remaining sources still load. The alternative,
    /// dropping every hook, is strictly worse: the invalid source contributes
    /// nothing either way, and the valid ones may be the gates enforcing
    /// policy.
    ///
    /// Entry-level errors do not even reach this point: individual malformed
    /// entries within a source are skipped by `parse_settings_hooks`, so the
    /// valid entries in that same source still load. The `Result` return is
    /// kept for compatibility, but per-source structural errors are isolated
    /// here and logged rather than returned.
    ///
    /// The resulting registry sorts by tier first, then priority, exactly like
    /// one built with [`register`](Self::register).
    pub fn from_settings_sources<'a, I>(sources: I) -> Result<Self, HookError>
    where
        I: IntoIterator<Item = (HookTier, &'a serde_json::Value)>,
    {
        let mut hooks = Vec::new();
        for (tier, value) in sources {
            match Self::parse_settings_hooks(value, tier) {
                Ok(parsed) => hooks.extend(parsed),
                Err(error) => match tier {
                    // A managed source carries policy the user cannot repair;
                    // losing it is an operator-visible problem. Say so at
                    // error level, but keep every other source's hooks.
                    HookTier::Managed => tracing::error!(
                        tier = ?tier,
                        %error,
                        "hook source is structurally invalid; continuing without it"
                    ),
                    HookTier::Plugin | HookTier::Core => tracing::warn!(
                        tier = ?tier,
                        %error,
                        "hook source is structurally invalid; continuing without it"
                    ),
                },
            }
        }
        Self::warn_about_inert_hooks(&hooks);
        Ok(Self {
            hooks,
            once_fired: Mutex::new(Vec::new()),
            action_runner: None,
            request_handler: None,
        })
    }

    /// Install API: turn the registry into the shared executor the engine
    /// takes, so `engine.set_hooks(registry.into_executor())` is one line.
    ///
    /// `Arc` rather than `Box` because a watcher task may fire an event while
    /// the turn owns the engine.
    #[must_use]
    pub fn into_executor(self) -> Arc<dyn HookExecutor + Send + Sync> {
        Arc::new(self)
    }

    /// Absolute paths the installed `FileChanged` hooks asked to watch.
    ///
    /// The static `watch` field is a request from the hook author, so it is
    /// read from the configuration rather than from a fired result. A hook
    /// configured for `*` is included: it matches `FileChanged` too.
    ///
    /// Session-returned paths (`watchPaths`) are separate — the engine merges
    /// them with this list once `SessionStart` has run.
    #[must_use]
    pub fn watch_paths(&self) -> Vec<String> {
        let mut paths = Vec::new();
        for entry in &self.hooks {
            let watches_files = entry.config.event == "*"
                || entry
                    .config
                    .event
                    .parse::<HookEvent>()
                    .is_ok_and(|event| event == HookEvent::FileChanged);
            if !watches_files {
                continue;
            }
            if let Some(watch) = &entry.config.watch {
                paths.extend(watch.iter().cloned());
            }
        }
        dedupe(paths)
    }

    /// Report hooks whose event nothing ever fires.
    ///
    /// A hook on an event Codape does not fire matches nothing and runs
    /// never. That is indistinguishable from a working hook until someone
    /// notices it did not run, so it is said out loud at load.
    fn warn_about_inert_hooks(hooks: &[HookEntry]) {
        for entry in hooks {
            let hook = &entry.config;
            if hook.event == "*" {
                continue;
            }
            match hook.event.parse::<HookEvent>() {
                Ok(event) if event.is_triggered() => {}
                Ok(event) => tracing::warn!(
                    event = %event,
                    command = %hook.command,
                    "hook configured for an event Codape does not fire — it will never run"
                ),
                Err(unknown) => tracing::warn!(
                    event = %unknown,
                    command = %hook.command,
                    "hook configured for an unknown event — it will never run"
                ),
            }
        }
    }

    /// Register a hook configuration, in the tier the config carries.
    ///
    /// The settings-only modifiers (`if`, `once`, `statusMessage`,
    /// `continueOnBlock`) are not part of [`HookConfig`]; a programmatically
    /// registered hook has none, and a settings-loaded one keeps the ones its
    /// entry declared.
    pub fn register(&mut self, config: HookConfig) {
        self.hooks.push(HookEntry {
            config,
            modifiers: HookModifiers::default(),
        });
    }

    /// Register a hook configuration in an explicit tier, overriding the tier
    /// the config carries.
    pub fn register_in_tier(&mut self, tier: HookTier, mut config: HookConfig) {
        config.tier = tier;
        self.register(config);
    }

    /// Find hooks matching the given event, in chain order.
    ///
    /// Chain order is tier first — managed, then plugin, then core — and
    /// priority (highest first) only within a tier. Insertion order breaks
    /// remaining ties. Tier order is a security property: a managed hook runs
    /// ahead of a repository-controlled one no matter what priority the
    /// repository gives itself.
    #[must_use]
    pub fn matches_for_event(&self, event: &HookEvent) -> Vec<&HookConfig> {
        self.matches_for_event_name(event.as_str())
    }

    /// Every hook this registry holds, in chain order.
    ///
    /// `/hooks` used to read a directory nothing installs into and then report
    /// "no hooks" while a configured hook ran on every tool call. This is the
    /// list that answers "what is installed" instead.
    #[must_use]
    pub fn configured(&self) -> Vec<&HookConfig> {
        let mut configs: Vec<&HookConfig> = self.hooks.iter().map(|entry| &entry.config).collect();
        // Stable sort, same key as matching: tier order is what decides who
        // runs first, so the listing shows the same order.
        configs.sort_by_key(|config| (config.tier, std::cmp::Reverse(config.priority)));
        configs
    }

    /// How many hooks this registry holds.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.hooks.len()
    }

    /// Whether this registry holds no hooks.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// Find hooks matching the given event name string, in chain order.
    ///
    /// Both sides are parsed as a [`HookEvent`] before comparing, so a
    /// configured historical alias such as `PostToolUseFail` matches the
    /// canonical `PostToolUseFailure` that is fired. Names that do not parse
    /// match nothing (except `"*"`): matching raw strings would make every
    /// alias and every typo silently inert.
    ///
    /// This is the *event* half of matching only. Whether a hook's `if`
    /// condition admits this particular event is decided when it runs, because
    /// the condition needs the event's input.
    fn matches_for_event_name(&self, event_name: &str) -> Vec<&HookConfig> {
        self.matched_indices(event_name)
            .into_iter()
            .map(|index| &self.hooks[index].config)
            .collect()
    }

    /// Indices of the hooks matching `event_name`, in chain order.
    ///
    /// Chain order is tier first — managed, then plugin, then core — and
    /// priority (highest first) only within a tier. Insertion order breaks
    /// remaining ties.
    fn matched_indices(&self, event_name: &str) -> Vec<usize> {
        let fired = event_name.parse::<HookEvent>().ok();
        let mut indices: Vec<usize> = self
            .hooks
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                if entry.config.event == "*" {
                    return true;
                }
                match (entry.config.event.parse::<HookEvent>(), fired) {
                    (Ok(configured), Some(fired)) => configured == fired,
                    _ => false,
                }
            })
            .map(|(index, _)| index)
            .collect();
        // Stable sort: tier ascending, then priority descending. Equal keys
        // keep registration order.
        indices.sort_by_key(|&index| {
            let config = &self.hooks[index].config;
            (config.tier, std::cmp::Reverse(config.priority))
        });
        indices
    }

    /// Claim a `once` hook's one run: `true` the first time, `false` after.
    fn claim_once(&self, index: usize) -> bool {
        let mut fired = self
            .once_fired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if fired.contains(&index) {
            false
        } else {
            fired.push(index);
            true
        }
    }

    /// Surface a hook's `statusMessage`, if it has one.
    fn announce_status(entry: &HookEntry, event_name: &str) {
        if let Some(message) = entry.modifiers.status_message.as_deref() {
            tracing::info!(
                hook = %entry.config.label(),
                event = %event_name,
                status = %message,
                "hook running"
            );
        }
    }

    /// Run the hooks at `indices`, applying each one's modifiers.
    ///
    /// A hook is skipped — never failed — when its `if` condition does not
    /// admit the event, or when a `once` hook has already run. The returned
    /// [`FiredHook`] carries the two decisions the caller needs: whether a
    /// `stop` counts as a block, and the hook's result.
    async fn run_entries(
        &self,
        indices: Vec<usize>,
        event_name: &str,
        input: &HookInput,
    ) -> Vec<FiredHook> {
        let event = event_name.parse::<HookEvent>().ok();
        let mut fired = Vec::new();
        for index in indices {
            let entry = &self.hooks[index];
            if !entry.admits(event, input) {
                continue;
            }
            if entry.modifiers.once && !self.claim_once(index) {
                continue;
            }
            Self::announce_status(entry, event_name);
            let mut result = execute_hook_with_timeout(
                &entry.config,
                input,
                self.action_runner.as_deref(),
                self.request_handler.as_deref(),
            )
            .await;
            if let Ok(execution) = result.as_mut() {
                execution
                    .status_message
                    .clone_from(&entry.modifiers.status_message);
            }
            fired.push(FiredHook {
                continue_on_block: entry.modifiers.continue_on_block,
                result,
            });
        }
        fired
    }

    /// Execute matching hooks synchronously for a named event.
    async fn execute_sync_for_event(&self, event_name: &str, input: &HookInput) -> Vec<FiredHook> {
        self.run_entries(self.matched_indices(event_name), event_name, input)
            .await
    }

    /// Execute matching hooks synchronously (sequential, collect results).
    pub async fn execute_sync(
        &self,
        event: &HookEvent,
        input: &HookInput,
    ) -> Vec<Result<HookExecutionResult, HookError>> {
        self.run_entries(self.matched_indices(event.as_str()), event.as_str(), input)
            .await
            .into_iter()
            .map(|fired| fired.result)
            .collect()
    }

    /// Execute matching hooks asynchronously (spawn tasks, collect results).
    pub async fn execute_async(
        &self,
        event: &HookEvent,
        input: &HookInput,
    ) -> Vec<Result<HookExecutionResult, HookError>> {
        let event_name = event.as_str();
        let mut handles = Vec::new();
        for index in self.matched_indices(event_name) {
            let entry = &self.hooks[index];
            if !entry.admits(Some(*event), input) {
                continue;
            }
            if entry.modifiers.once && !self.claim_once(index) {
                continue;
            }
            Self::announce_status(entry, event_name);
            let hook = entry.config.clone();
            let status_message = entry.modifiers.status_message.clone();
            let input = input.clone();
            let runner = self.action_runner.clone();
            let requests = self.request_handler.clone();
            let handle = tokio::spawn(async move {
                let mut result = execute_hook_with_timeout(
                    &hook,
                    &input,
                    runner.as_deref(),
                    requests.as_deref(),
                )
                .await;
                if let Ok(execution) = result.as_mut() {
                    execution.status_message = status_message;
                }
                result
            });
            handles.push(handle);
        }
        let mut results = Vec::new();
        for handle in handles {
            match handle.await {
                Ok(result) => results.push(result),
                Err(e) => results.push(Err(HookError::SpawnFailed(e.to_string()))),
            }
        }
        results
    }
}

/// One hook that ran for an event, with the decisions the caller needs.
struct FiredHook {
    /// Whether a deliberate `stop` from this hook must not stop the turn.
    continue_on_block: bool,
    /// The hook's result, or why it could not answer.
    result: Result<HookExecutionResult, HookError>,
}

impl Default for HookRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl HookExecutor for HookRegistry {
    async fn fire_hook(
        &self,
        event_name: &str,
        input: &str,
        context: &HashMap<String, String>,
    ) -> HookFireResult {
        // Build hook input. The tool's arguments travel in `context`, so a
        // hook's `if` rule can match on them (`Bash(git*)`); the scheduler
        // puts them under `tool_input`.
        let hook_input = HookInput {
            event: event_name.to_string(),
            session_id: context.get("session_id").cloned(),
            input: Some(input.to_string()),
            context: context.get("tool_input").cloned(),
        };

        // Execute matching hooks for this event
        let results = self.execute_sync_for_event(event_name, &hook_input).await;

        // Whether a failure here can deny. Only the events whose firing site
        // reads `stop` as a gate can (see `HookEvent::is_gating`); an unknown
        // event name fires nowhere, so it cannot.
        let gating = event_name
            .parse::<HookEvent>()
            .is_ok_and(HookEvent::is_gating);

        let mut combined = HookFireResult::default();
        for fired in results {
            match fired.result {
                Ok(r) => {
                    // A hook that set `continueOnBlock` blocks only itself: its
                    // `stop` is recorded but does not stop the turn.
                    if matches!(r.hook_result.action, HookAction::Stop) && !fired.continue_on_block
                    {
                        combined.stop = true;
                    }
                    if r.hook_result.updated_input.is_some() {
                        combined.updated_input = r.hook_result.updated_input;
                    }
                    if r.hook_result.updated_tool_output.is_some() {
                        combined.updated_tool_output = r.hook_result.updated_tool_output;
                    }
                    combined.watch_paths.extend(r.hook_result.watch_paths);
                }
                Err(e) => {
                    // Fail closed: a hook that could not answer is not an
                    // allow. Record the failure, and on a gating event deny.
                    // `continueOnBlock` does not reach this arm: it softens a
                    // decision, not the absence of one.
                    combined.failed = true;
                    combined.errors.push(format!("{e}"));
                }
            }
        }
        if combined.failed && gating {
            combined.stop = true;
        }
        combined.watch_paths = dedupe(combined.watch_paths);
        combined
    }

    fn watch_paths(&self) -> Vec<String> {
        Self::watch_paths(self)
    }
}

// ─── Hook Matcher ───────────────────────────────────────────────────────────

/// Matcher for finding hooks by event.
#[derive(Debug)]
pub struct HookMatcher<'a> {
    registry: &'a HookRegistry,
}

impl<'a> HookMatcher<'a> {
    /// Create a new matcher from a registry.
    #[must_use]
    pub const fn new(registry: &'a HookRegistry) -> Self {
        Self { registry }
    }

    /// Find all hooks matching the given event.
    #[must_use]
    pub fn matches(&self, event: &HookEvent) -> Vec<&'a HookConfig> {
        self.registry.matches_for_event(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A non-string entry in a path-typed field rejects the whole field, and
    /// says why: the field is all-or-nothing, so silently keeping the strings
    /// would hide that the hook's intent was half-understood.
    #[test]
    fn a_non_string_path_entry_is_logged() {
        let capture = codape_test_utils::capture_logs();
        let paths = parse_absolute_paths(&serde_json::json!(["/tmp/a", 7]), "watch");
        assert!(paths.is_empty());
        assert!(
            capture.contains("must contain only path strings"),
            "{:?}",
            capture.messages()
        );
    }

    /// A relative watch path is useless (it resolves against whatever working
    /// directory the watcher happens to hold), so the field is dropped loudly.
    #[test]
    fn a_relative_path_entry_is_logged() {
        let capture = codape_test_utils::capture_logs();
        let paths = parse_absolute_paths(&serde_json::json!(["relative/dir"]), "watch");
        assert!(paths.is_empty());
        assert!(
            capture.contains("contains a relative path"),
            "{:?}",
            capture.messages()
        );
    }

    /// A hook on an event nothing fires runs never; that is indistinguishable
    /// from a working hook unless it is said at load.
    #[test]
    fn an_inert_hook_is_announced() {
        let capture = codape_test_utils::capture_logs();
        let entry = HookEntry {
            config: tiered("NoSuchEvent", "echo hi", HookTier::Core, 0),
            modifiers: HookModifiers::default(),
        };
        HookRegistry::warn_about_inert_hooks(std::slice::from_ref(&entry));
        assert!(
            capture.contains("unknown event") && capture.contains("will never run"),
            "{:?}",
            capture.messages()
        );
    }

    /// `statusMessage` is the hook's own line in the transcript feed; a hook
    /// that carries one has it announced with the event it is running for.
    #[test]
    fn a_status_message_is_announced() {
        let capture = codape_test_utils::capture_logs();
        let entry = HookEntry {
            config: tiered("PreToolUse", "echo hi", HookTier::Core, 0),
            modifiers: HookModifiers {
                status_message: Some("checking the diff".into()),
                ..HookModifiers::default()
            },
        };
        HookRegistry::announce_status(&entry, "PreToolUse");
        assert!(
            capture.contains("checking the diff"),
            "{:?}",
            capture.messages()
        );
    }

    /// A dry-run hook says it would have run, with its event, and does not.
    #[tokio::test]
    async fn a_dry_run_hook_is_announced() {
        let capture = codape_test_utils::capture_logs();
        let mut hook = tiered("SessionStart", "echo hi", HookTier::Core, 0);
        hook.dry_run = true;
        let input = HookInput {
            event: "SessionStart".to_string(),
            session_id: None,
            input: None,
            context: None,
        };
        let _ = execute_hook_with_timeout(&hook, &input, None, None).await;
        assert!(
            capture.contains("Hook would execute (dry-run)"),
            "{:?}",
            capture.messages()
        );
    }

    /// A hook that exits non-zero did not answer, and its stderr explains why;
    /// the excerpt is what makes the failure actionable.
    #[tokio::test]
    async fn a_nonzero_exit_logs_the_stderr_excerpt() {
        let capture = codape_test_utils::capture_logs();
        let hook = tiered(
            "SessionStart",
            "printf 'boom\n' >&2; exit 3",
            HookTier::Core,
            0,
        );
        let input = HookInput {
            event: "SessionStart".to_string(),
            session_id: None,
            input: None,
            context: None,
        };
        let result = execute_hook_with_timeout(&hook, &input, None, None).await;
        assert!(result.is_err(), "a failing hook must not report success");
        assert!(
            capture.contains("hook exited non-zero") && capture.contains("boom"),
            "{:?}",
            capture.messages()
        );
    }

    /// A streaming hook's `log` message is a note for the operator; a hook
    /// that only logs is a valid hook, and the note must reach the log.
    #[tokio::test]
    async fn a_streaming_hook_log_line_is_captured() {
        let capture = codape_test_utils::capture_logs();
        let mut hook = tiered(
            "SessionStart",
            r#"echo '{"type":"log","message":"working on it"}'; echo '{"action":"continue"}'"#,
            HookTier::Core,
            0,
        );
        hook.stream = true;
        let input = HookInput {
            event: "SessionStart".to_string(),
            session_id: None,
            input: None,
            context: None,
        };
        let result = execute_hook_with_timeout(&hook, &input, None, None).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            capture.contains("hook log: working on it"),
            "{:?}",
            capture.messages()
        );
    }

    #[test]
    fn hook_registry_starts_empty() {
        let registry = HookRegistry::new();
        assert!(
            registry
                .matches_for_event(&HookEvent::SessionStart)
                .is_empty()
        );
    }

    #[test]
    fn register_and_match_single_hook() {
        let mut registry = HookRegistry::new();
        registry.register(HookConfig {
            watch: None,
            event: "SessionStart".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: "echo hello".to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 5000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        });

        let matches = registry.matches_for_event(&HookEvent::SessionStart);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].command, "echo hello");
    }

    #[test]
    fn wildcard_hook_matches_all_events() {
        let mut registry = HookRegistry::new();
        registry.register(HookConfig {
            watch: None,
            event: "*".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: "echo all".to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 5000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        });

        assert_eq!(
            registry.matches_for_event(&HookEvent::SessionStart).len(),
            1
        );
        assert_eq!(registry.matches_for_event(&HookEvent::Stop).len(), 1);
    }

    /// Settings written with the historical `PostToolUseFail` spelling used to
    /// parse but then never match: matching compared the raw configured string
    /// against the canonical fired name. Both sides are canonicalized now.
    #[tokio::test]
    async fn legacy_event_alias_hook_fires_on_the_canonical_event() {
        let mut registry = HookRegistry::new();
        registry.register(tiered(
            "PostToolUseFail",
            r#"echo '{"action":"continue","additional_context":"alias fired"}'"#,
            HookTier::Core,
            0,
        ));

        let results = registry
            .execute_sync(
                &HookEvent::PostToolUseFailure,
                &HookInput {
                    event: "PostToolUseFailure".to_string(),
                    session_id: None,
                    input: Some("{}".to_string()),
                    context: None,
                },
            )
            .await;

        assert_eq!(results.len(), 1, "the alias must match the fired name");
        assert_eq!(
            results[0]
                .as_ref()
                .unwrap()
                .hook_result
                .additional_context
                .as_deref(),
            Some("alias fired")
        );
    }

    /// Canonicalizing the configured name must not turn unknown names into
    /// matches, and the wildcard must keep matching every event.
    #[test]
    fn canonical_matching_keeps_wildcards_and_drops_unknown_names() {
        let mut registry = HookRegistry::new();
        registry.register(tiered("*", "wildcard", HookTier::Core, 0));
        registry.register(tiered("NoSuchEvent", "unknown", HookTier::Core, 0));

        let matches = registry.matches_for_event(&HookEvent::PreToolUse);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].command, "wildcard");
    }

    #[test]
    fn load_from_settings_parses_hooks() {
        let value = serde_json::json!({
            "hooks": [
                {
                    "event": "PreToolUse",
                    "command": "echo pre",
                    "env": {"FOO": "bar"}
                }
            ]
        });
        let registry = HookRegistry::load_from_settings(&value).unwrap();
        let matches = registry.matches_for_event(&HookEvent::PreToolUse);
        assert_eq!(matches.len(), 1);
    }

    /// `Settings.hooks` is the bare array under the `hooks` key, not a wrapped
    /// object. The install API must accept that shape, or the one-line wiring
    /// does not work.
    #[test]
    fn load_from_settings_accepts_a_bare_hooks_array() {
        let value = serde_json::json!([
            { "event": "PreToolUse", "command": "echo pre" }
        ]);
        let registry = HookRegistry::from_settings_json(&value).unwrap();
        assert_eq!(registry.matches_for_event(&HookEvent::PreToolUse).len(), 1);
    }

    #[test]
    fn load_from_settings_null_returns_empty() {
        let registry = HookRegistry::load_from_settings(&serde_json::Value::Null).unwrap();
        assert!(
            registry
                .matches_for_event(&HookEvent::SessionStart)
                .is_empty()
        );
    }

    #[test]
    fn load_from_settings_invalid_json_errors() {
        let value = serde_json::json!({"hooks": "not an array"});
        let result = HookRegistry::load_from_settings(&value);
        assert!(result.is_err());
    }

    #[test]
    fn parse_hook_output_line_continue() {
        let line = r#"{"action": "continue", "suppress_output": false}"#;
        let result = parse_hook_output_line(line).unwrap();
        assert!(matches!(result.action, HookAction::Continue));
        assert!(!result.suppress_output);
    }

    #[test]
    fn parse_hook_output_line_stop() {
        let line = r#"{"action": "stop", "suppress_output": true}"#;
        let result = parse_hook_output_line(line).unwrap();
        assert!(matches!(result.action, HookAction::Stop));
        assert!(result.suppress_output);
    }

    #[test]
    fn parse_hook_output_line_updated_input() {
        let line = r#"{"action": "continue", "updated_input": "new prompt"}"#;
        let result = parse_hook_output_line(line).unwrap();
        assert_eq!(result.updated_input, Some("new prompt".to_string()));
    }

    /// An absolute path that exists on every platform the tests run on.
    fn absolute(name: &str) -> String {
        std::env::temp_dir()
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn watch_paths_accepts_a_single_string() {
        let path = absolute("codape-watch-one");
        let line = serde_json::json!({
            "action": "continue",
            "watchPaths": path,
        })
        .to_string();
        let result = parse_hook_output_line(&line).unwrap();
        assert_eq!(result.watch_paths, vec![path]);
    }

    #[test]
    fn watch_paths_accepts_an_array() {
        let first = absolute("codape-watch-a");
        let second = absolute("codape-watch-b");
        let line = serde_json::json!({
            "action": "continue",
            "watchPaths": [first, second],
        })
        .to_string();
        let result = parse_hook_output_line(&line).unwrap();
        assert_eq!(result.watch_paths, vec![first, second]);
    }

    /// One relative path poisons the whole field: watching some of what the
    /// hook asked for and silently dropping the rest is worse than watching
    /// nothing, because the hook cannot tell which happened.
    #[test]
    fn watch_paths_rejects_the_whole_field_when_any_path_is_relative() {
        let good = absolute("codape-watch-good");
        let line = serde_json::json!({
            "action": "continue",
            "watchPaths": [good, "relative/path"],
        })
        .to_string();
        let result = parse_hook_output_line(&line).unwrap();
        assert!(
            result.watch_paths.is_empty(),
            "a relative path must reject the whole watchPaths field: {:?}",
            result.watch_paths
        );
    }

    #[test]
    fn watch_paths_rejects_non_string_entries() {
        let good = absolute("codape-watch-good");
        let line = serde_json::json!({
            "action": "continue",
            "watchPaths": [good, 7],
        })
        .to_string();
        let result = parse_hook_output_line(&line).unwrap();
        assert!(result.watch_paths.is_empty());
    }

    /// The historical snake_case spelling keeps working, so a hook written
    /// against the old host contract is not silently inert.
    #[test]
    fn parse_hook_output_line_watch_paths_legacy_spelling() {
        let first = absolute("codape-watch-src");
        let second = absolute("codape-watch-lib");
        let line = serde_json::json!({
            "action": "continue",
            "watch_paths": [first, second],
        })
        .to_string();
        let result = parse_hook_output_line(&line).unwrap();
        assert_eq!(result.watch_paths, vec![first, second]);
    }

    /// A PostToolUse hook may rewrite what the model sees, in either
    /// spelling the reference and this host use.
    #[test]
    fn parse_hook_output_line_reads_updated_tool_output() {
        let camel = serde_json::json!({
            "action": "continue",
            "updatedToolOutput": "redacted",
        })
        .to_string();
        assert_eq!(
            parse_hook_output_line(&camel).unwrap().updated_tool_output,
            Some("redacted".to_string())
        );

        let snake = serde_json::json!({
            "action": "continue",
            "updated_tool_output": "reformatted",
        })
        .to_string();
        assert_eq!(
            parse_hook_output_line(&snake).unwrap().updated_tool_output,
            Some("reformatted".to_string())
        );

        let none = serde_json::json!({"action": "continue"}).to_string();
        assert_eq!(
            parse_hook_output_line(&none).unwrap().updated_tool_output,
            None
        );
    }

    #[test]
    fn hook_config_accepts_watch_as_a_string_or_array() {
        let one = absolute("codape-static-watch-one");
        let two = absolute("codape-static-watch-two");

        let string_form = serde_json::json!({
            "event": "FileChanged",
            "command": "echo {}",
            "watch": one,
        });
        let registry = HookRegistry::load_from_settings(&serde_json::json!([string_form])).unwrap();
        assert_eq!(registry.watch_paths(), vec![one.clone()]);

        let array_form = serde_json::json!({
            "event": "FileChanged",
            "command": "echo {}",
            "watch": [one, two],
        });
        let registry = HookRegistry::load_from_settings(&serde_json::json!([array_form])).unwrap();
        assert_eq!(registry.watch_paths(), vec![one, two]);

        // Direct deserialization of `HookConfig` uses the same rule.
        let config: HookConfig = serde_json::from_value(serde_json::json!({
            "event": "FileChanged",
            "command": "echo {}",
            "watch": absolute("codape-static-watch-direct"),
        }))
        .unwrap();
        assert_eq!(
            config.watch,
            Some(vec![absolute("codape-static-watch-direct")])
        );
    }

    #[test]
    fn hook_config_rejects_a_relative_static_watch() {
        let settings = serde_json::json!([{
            "event": "FileChanged",
            "command": "echo {}",
            "watch": ["relative/path"],
        }]);
        let registry = HookRegistry::load_from_settings(&settings).unwrap();
        assert!(
            registry.watch_paths().is_empty(),
            "a relative static watch path must be discarded: {:?}",
            registry.watch_paths()
        );
    }

    /// `watch` on a hook that cannot match `FileChanged` asks for something
    /// that hook can never observe, so it is not advertised to the watcher.
    #[test]
    fn static_watch_is_collected_only_from_file_changed_hooks() {
        let path = absolute("codape-static-watch-scope");
        let settings = serde_json::json!([
            {"event": "SessionStart", "command": "echo {}", "watch": path},
            {"event": "FileChanged", "command": "echo {}", "watch": path},
        ]);
        let registry = HookRegistry::load_from_settings(&settings).unwrap();
        assert_eq!(registry.watch_paths(), vec![path]);
    }

    #[test]
    fn parse_hook_output_line_permission_decision() {
        let line = r#"{"action": "continue", "permission_decision": {"allow": true, "allow_for_path": null, "reason": "safe"}}"#;
        let result = parse_hook_output_line(line).unwrap();
        assert!(result.permission_decision.is_some());
        let decision = result.permission_decision.unwrap();
        assert!(decision.allow);
    }

    #[test]
    fn parse_hook_output_line_missing_fields_defaults() {
        let line = r"{}";
        let result = parse_hook_output_line(line).unwrap();
        assert!(matches!(result.action, HookAction::Continue));
        assert!(!result.suppress_output);
        assert!(result.updated_input.is_none());
        assert!(result.watch_paths.is_empty());
    }

    #[test]
    fn parse_hook_output_line_invalid_json() {
        let line = "not json";
        let result = parse_hook_output_line(line);
        assert!(matches!(result, Err(HookError::JsonError(_))));
    }

    #[test]
    fn hook_matcher_matches_registered_hooks() {
        let mut registry = HookRegistry::new();
        registry.register(HookConfig {
            watch: None,
            event: "PreToolUse".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: "echo".to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 5000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        });
        registry.register(HookConfig {
            watch: None,
            event: "*".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: "echo all".to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 5000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        });

        let matcher = HookMatcher::new(&registry);
        let matches = matcher.matches(&HookEvent::PreToolUse);
        assert_eq!(matches.len(), 2);
    }

    #[test]
    fn hook_matcher_no_match_for_unregistered_event() {
        let registry = HookRegistry::new();
        let matcher = HookMatcher::new(&registry);
        assert!(matcher.matches(&HookEvent::Stop).is_empty());
    }

    #[test]
    fn build_hook_env_includes_metadata() {
        let hook = HookConfig {
            watch: None,
            event: "SessionStart".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: "echo".to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: std::iter::once(("MY_VAR".to_string(), "my_val".to_string())).collect(),
            cwd: None,
            internal: false,
            timeout_ms: 5000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        };
        let input = HookInput {
            event: "SessionStart".to_string(),
            session_id: Some("sess_123".to_string()),
            input: None,
            context: None,
        };
        let env = build_hook_env(&hook, &input);
        assert_eq!(env.get("CODAPE_HOOK_EVENT").unwrap(), "SessionStart");
        assert_eq!(env.get("CODAPE_SESSION_ID").unwrap(), "sess_123");
        assert_eq!(env.get("MY_VAR").unwrap(), "my_val");
    }

    #[test]
    fn event_as_str_maps_correctly() {
        assert_eq!(HookEvent::PreToolUse.as_str(), "PreToolUse");
        assert_eq!(HookEvent::PostToolUseFailure.as_str(), "PostToolUseFailure");
        assert_eq!(HookEvent::PostCompact.as_str(), "PostCompact");
        assert_eq!(HookEvent::Stop.as_str(), "Stop");
    }

    #[test]
    fn event_name_round_trips_and_accepts_legacy_alias() {
        use std::str::FromStr;
        for event in <HookEvent as strum::IntoEnumIterator>::iter() {
            assert_eq!(HookEvent::from_str(event.as_str()), Ok(event));
        }
        // 历史写法仍可解析到同一事件
        assert_eq!(
            HookEvent::from_str("PostToolUseFail"),
            Ok(HookEvent::PostToolUseFailure)
        );
        assert!(HookEvent::from_str("NoSuchEvent").is_err());
    }

    #[tokio::test]
    async fn execute_hook_returns_continue_for_answering_command() {
        let hook = HookConfig {
            watch: None,
            event: "SessionStart".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: r#"echo '{"action":"continue"}'"#.to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 5000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        };
        let input = HookInput {
            event: "SessionStart".to_string(),
            session_id: None,
            input: None,
            context: None,
        };
        let result = execute_hook_with_timeout(&hook, &input, None, None)
            .await
            .unwrap();
        assert!(matches!(result.hook_result.action, HookAction::Continue));
        assert_eq!(result.exit_code, 0);
    }

    /// A hook that prints something that is not a hook result has not answered,
    /// so the run is an error rather than a silent Continue.
    #[tokio::test]
    async fn execute_hook_rejects_unparseable_output() {
        let hook = HookConfig {
            watch: None,
            event: "SessionStart".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: "echo hello".to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 5000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        };
        let input = HookInput {
            event: "SessionStart".to_string(),
            session_id: None,
            input: None,
            context: None,
        };
        let result = execute_hook_with_timeout(&hook, &input, None, None).await;
        assert!(matches!(result, Err(HookError::UnparseableOutput(_))));
    }

    #[tokio::test]
    async fn execute_hook_timeout_kills_process() {
        let hook = HookConfig {
            watch: None,
            event: "Stop".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: "sleep 10".to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 50,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        };
        let input = HookInput {
            event: "Stop".to_string(),
            session_id: None,
            input: None,
            context: None,
        };
        let result = execute_hook_with_timeout(&hook, &input, None, None).await;
        assert!(matches!(result, Err(HookError::Timeout(50))));
    }

    /// The heartbeat the backgrounding hook leaves, once it has ticked.
    ///
    /// The file is written through a rename, so a reader never sees it empty
    /// or half-written: the shell truncates `probe.tick.new` and renames it
    /// over `probe.tick`, and `rename(2)` is atomic within one directory.
    #[cfg(unix)]
    fn heartbeat(directory: &std::path::Path) -> Option<String> {
        std::fs::read_to_string(directory.join("probe.tick"))
            .ok()
            .map(|text| text.trim().to_string())
    }

    /// A hook that backgrounds a process and then hangs. Only killing the
    /// direct child would leave the background process running.
    ///
    /// The background process reports liveness through a heartbeat file
    /// rather than the pid it could write with `$!`. A pid is not usable here:
    /// hooks default to confinement, confinement on a Linux host with `bwrap`
    /// is bubblewrap, and `codape_core::sandbox::bubblewrap_args` unshares the
    /// PID namespace — so the `$!` a hook sees is local to that namespace. Probing it from the
    /// test process either finds nothing or, for a small number, an unrelated
    /// kernel thread that never exits. That is exactly what made
    /// `the background process 4 survived` fire on ubuntu-26.04 (whose image
    /// ships `bwrap`, unlike 24.04's) while the tree had in fact been killed.
    /// A file's contents are outside every namespace, so this observation
    /// means the same thing for bwrap, Landlock, and `sandbox-exec`.
    #[cfg(unix)]
    fn backgrounding_hook(directory: &std::path::Path, timeout_ms: u64) -> HookConfig {
        HookConfig {
            watch: None,
            event: "Stop".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: "sh -c 'n=0; while :; do n=$((n + 1)); \
                      echo $n > probe.tick.new && mv probe.tick.new probe.tick; \
                      sleep 0.02; done & sleep 30'"
                .to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: Some(directory.to_path_buf()),
            internal: false,
            timeout_ms,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        }
    }

    /// Wait until the backgrounded process stops running, observed through
    /// its heartbeat.
    ///
    /// A tick that fails to advance for five consecutive polls is the signal:
    /// the loop ticks every 20ms and the polls are 50ms apart, so a live
    /// process moves the counter several times per poll. Several quiet polls
    /// rather than one keeps a scheduler stall under the suite's load from
    /// reading as an exit — and 250ms is still far shorter than the 20ms tick
    /// a survivor produces, so it cannot hide one.
    #[cfg(unix)]
    async fn wait_for_background_exit(directory: &std::path::Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);

        // The caller may have cancelled the execution before the hook got as
        // far as its first tick, so the file is waited for too.
        let mut last = loop {
            if let Some(tick) = heartbeat(directory) {
                break tick;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the hook never wrote its heartbeat"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };

        let mut quiet = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let current = heartbeat(directory).expect("the heartbeat file disappeared");
            if current == last {
                quiet += 1;
                if quiet == 5 {
                    return;
                }
            } else {
                quiet = 0;
                last = current;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the background process is still running after its tree was killed (tick {last})"
            );
        }
    }

    /// `kill_on_drop` only signals the direct child. A hook that backgrounds a
    /// process must not leave it running after the timeout: the engine owns
    /// the hook's whole process group.
    #[cfg(unix)]
    #[tokio::test]
    async fn execute_hook_timeout_kills_backgrounded_descendants() {
        let directory = tempfile::tempdir().unwrap();
        let hook = backgrounding_hook(directory.path(), 800);
        let input = HookInput {
            event: "Stop".to_string(),
            session_id: None,
            input: None,
            context: None,
        };

        let result = execute_hook_with_timeout(&hook, &input, None, None).await;
        assert!(matches!(result, Err(HookError::Timeout(800))), "{result:?}");

        wait_for_background_exit(directory.path()).await;
    }

    /// The tree kill also covers a hook running under the OS sandbox: the
    /// confinement wrapper must not hide the backgrounded process from the
    /// group kill.
    #[cfg(unix)]
    #[tokio::test]
    async fn execute_hook_timeout_kills_a_sandboxed_tree() {
        let directory = tempfile::tempdir().unwrap();
        let mut hook = backgrounding_hook(directory.path(), 1500);
        hook.sandbox = Some(HookSandboxConfig {
            enabled: true,
            ..HookSandboxConfig::default()
        });
        let input = HookInput {
            event: "Stop".to_string(),
            session_id: None,
            input: None,
            context: None,
        };

        let result = execute_hook_with_timeout(&hook, &input, None, None).await;
        assert!(
            matches!(result, Err(HookError::Timeout(1500))),
            "{result:?}"
        );

        wait_for_background_exit(directory.path()).await;
    }

    /// The outer timeout drops the execution future instead of returning from
    /// it. The guard must still kill the tree when it is dropped.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_execution_kills_backgrounded_descendants() {
        let directory = tempfile::tempdir().unwrap();
        // A deadline far away, so only the caller's timeout cancels it.
        let hook = backgrounding_hook(directory.path(), 30_000);
        let input = HookInput {
            event: "Stop".to_string(),
            session_id: None,
            input: None,
            context: None,
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);

        let outcome = tokio::time::timeout(
            std::time::Duration::from_millis(800),
            execute_hook(&hook, &input, None, deadline),
        )
        .await;
        assert!(outcome.is_err(), "the caller cancelled the execution");

        wait_for_background_exit(directory.path()).await;
    }

    /// The old shell prefix could be undone by the hook itself. The limits are
    /// installed before exec now, so `ulimit -f unlimited` inside the hook
    /// cannot raise them and the write still fails.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_cannot_raise_its_own_limits() {
        let target =
            std::env::temp_dir().join(format!("codape-hook-limit-engine-{}", std::process::id()));
        let hook = HookConfig {
            watch: None,
            event: "Test".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: format!(
                "ulimit -f unlimited 2>/dev/null || true; \
                 head -c 2097152 /dev/zero > {}; echo '{{}}'",
                target.display()
            ),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 10_000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: Some(1),
            sandbox: None,
        };
        let input = HookInput {
            event: "Test".to_string(),
            session_id: None,
            input: None,
            context: None,
        };

        let result = execute_hook_with_timeout(&hook, &input, None, None).await;
        let written = std::fs::metadata(&target).map_or(0, |meta| meta.len());
        let _ = std::fs::remove_file(&target);

        assert!(
            result.is_ok(),
            "the hook's own answer should still be delivered: {result:?}"
        );
        assert!(
            written <= 1024 * 1024,
            "the hook raised its own file-size limit and wrote {written} bytes"
        );
    }

    /// `RLIMIT_CPU` is enforced by the kernel, not by the hook: a busy loop is
    /// stopped after the configured second even though the hook never checks
    /// anything.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_that_burns_cpu_past_its_limit_is_stopped() {
        let hook = HookConfig {
            watch: None,
            event: "Test".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: "while :; do :; done".to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 10_000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: Some(1),
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        };
        let input = HookInput {
            event: "Test".to_string(),
            session_id: None,
            input: None,
            context: None,
        };

        let result = execute_hook_with_timeout(&hook, &input, None, None).await;
        assert!(
            matches!(
                result,
                Err(HookError::ExecutionFailed(_) | HookError::Timeout(_))
            ),
            "the CPU limit did not stop the hook: {result:?}"
        );
    }

    // ─── Chain order: managed → plugin → core ───────────────────────────────

    fn tiered(event: &str, command: &str, tier: HookTier, priority: u32) -> HookConfig {
        HookConfig {
            watch: None,
            event: event.to_string(),
            kind: HookType::Command,
            command: command.to_string(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 5000,
            priority,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
            tier,
        }
    }

    /// Tier decides order before priority: a repository-controlled core hook
    /// with the highest priority still runs after a managed hook.
    #[test]
    fn chain_order_is_tier_then_priority() {
        let mut registry = HookRegistry::new();
        registry.register(tiered("PreToolUse", "core", HookTier::Core, 100));
        registry.register(tiered("PreToolUse", "plugin", HookTier::Plugin, 0));
        registry.register(tiered("PreToolUse", "managed", HookTier::Managed, 0));
        registry.register(tiered("PreToolUse", "core-low", HookTier::Core, 1));

        let commands: Vec<&str> = registry
            .matches_for_event(&HookEvent::PreToolUse)
            .iter()
            .map(|h| h.command.as_str())
            .collect();
        assert_eq!(commands, vec!["managed", "plugin", "core", "core-low"]);
    }

    /// Loading separate source documents into one registry keeps the tier of
    /// each source: a managed hook runs before a core hook that gives itself a
    /// higher priority, and the managed document is not also installed as core.
    #[test]
    fn multi_source_loading_preserves_tiers() {
        let managed = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "command": "managed", "priority": 0 }]
        });
        let core = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "command": "core", "priority": 100 }]
        });
        let registry = HookRegistry::from_settings_sources([
            (HookTier::Core, &core),
            (HookTier::Managed, &managed),
        ])
        .unwrap();

        let matches = registry.matches_for_event(&HookEvent::PreToolUse);
        let commands: Vec<&str> = matches.iter().map(|h| h.command.as_str()).collect();
        assert_eq!(commands, vec!["managed", "core"]);
        assert_eq!(matches[0].tier, HookTier::Managed);
        assert_eq!(matches[1].tier, HookTier::Core);
        // Exactly two hooks: the managed document was installed once, at its
        // own tier, not folded into core.
        assert_eq!(matches.len(), 2);
    }

    /// `configured()` lists every installed hook in the order the chain runs.
    ///
    /// `/hooks` reads this instead of a directory: it is the only way for the
    /// command to know that a hook is installed while none is firing.
    #[test]
    fn configured_lists_every_hook_in_chain_order() {
        let managed = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "command": "managed", "priority": 0 }]
        });
        let core = serde_json::json!({
            "hooks": [
                { "event": "PreToolUse", "command": "core", "priority": 100 },
                { "event": "SessionEnd", "command": "bye", "priority": 0 }
            ]
        });
        let registry = HookRegistry::from_settings_sources([
            (HookTier::Core, &core),
            (HookTier::Managed, &managed),
        ])
        .unwrap();

        assert_eq!(registry.len(), 3);
        assert!(!registry.is_empty());

        let commands: Vec<&str> = registry
            .configured()
            .into_iter()
            .map(|hook| hook.command.as_str())
            .collect();
        assert_eq!(commands, vec!["managed", "core", "bye"]);
        // Same tier ordering the executor uses, so the listing is not a second
        // opinion about who runs first.
        let tiers: Vec<HookTier> = registry.configured().iter().map(|h| h.tier).collect();
        assert_eq!(
            tiers,
            vec![HookTier::Managed, HookTier::Core, HookTier::Core]
        );
    }

    #[test]
    fn an_empty_registry_reports_empty() {
        let registry = HookRegistry::default();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
        assert!(registry.configured().is_empty());
    }

    /// A bad entry in the repository-controlled core document must not remove
    /// the administrator's managed `PreToolUse` gate. Before fault isolation a
    /// single typo made `from_settings_sources` return `Err` and the CLI
    /// install no hooks at all.
    #[test]
    fn a_malformed_core_hook_does_not_suppress_a_managed_hook() {
        let managed = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "command": "managed-gate" }]
        });
        // `command` is required for the `command` kind, so this entry is
        // invalid while the document shape itself is fine.
        let core = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "type": "command" }]
        });

        let registry = HookRegistry::from_settings_sources([
            (HookTier::Managed, &managed),
            (HookTier::Core, &core),
        ])
        .unwrap();

        let matches = registry.matches_for_event(&HookEvent::PreToolUse);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].command, "managed-gate");
        assert_eq!(matches[0].tier, HookTier::Managed);
    }

    /// Entry-level fault isolation applies both when an entry cannot be
    /// deserialized and when it deserializes but cannot be validated: the
    /// invalid entries are skipped and the valid entry in the same source is
    /// kept.
    #[test]
    fn one_invalid_entry_does_not_discard_valid_entries_in_its_source() {
        let value = serde_json::json!({
            "hooks": [
                // No `event`: fails to deserialize.
                { "command": "missing-event" },
                // Deserializes, but a `command` hook with no command is invalid.
                { "event": "PreToolUse", "type": "command" },
                // The one that must survive.
                { "event": "PreToolUse", "command": "kept" }
            ]
        });

        let registry = HookRegistry::load_from_settings(&value).unwrap();
        let commands: Vec<&str> = registry
            .matches_for_event(&HookEvent::PreToolUse)
            .iter()
            .map(|h| h.command.as_str())
            .collect();
        assert_eq!(commands, vec!["kept"]);
    }

    /// A structurally invalid document (here `hooks` is not an array) is
    /// isolated to its own source. The sources around it still load, whichever
    /// tier they are.
    #[test]
    fn a_structurally_invalid_source_does_not_discard_other_sources() {
        let bad = serde_json::json!({ "hooks": "not an array" });
        let managed = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "command": "managed-gate" }]
        });
        let core = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "command": "core-hook" }]
        });

        // A broken managed source must not discard the core source.
        let registry = HookRegistry::from_settings_sources([
            (HookTier::Managed, &bad),
            (HookTier::Core, &core),
        ])
        .unwrap();
        let commands: Vec<&str> = registry
            .matches_for_event(&HookEvent::PreToolUse)
            .iter()
            .map(|h| h.command.as_str())
            .collect();
        assert_eq!(commands, vec!["core-hook"]);

        // And a broken core source must not discard the managed source.
        let registry = HookRegistry::from_settings_sources([
            (HookTier::Managed, &managed),
            (HookTier::Core, &bad),
        ])
        .unwrap();
        let matches = registry.matches_for_event(&HookEvent::PreToolUse);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].command, "managed-gate");
        assert_eq!(matches[0].tier, HookTier::Managed);
    }

    /// Within a tier, higher priority still wins, and equal keys keep
    /// registration order.
    #[test]
    fn priority_breaks_ties_within_a_tier() {
        let mut registry = HookRegistry::new();
        registry.register(tiered("PreToolUse", "a", HookTier::Core, 0));
        registry.register(tiered("PreToolUse", "b", HookTier::Core, 5));
        registry.register(tiered("PreToolUse", "c", HookTier::Core, 5));

        let commands: Vec<&str> = registry
            .matches_for_event(&HookEvent::PreToolUse)
            .iter()
            .map(|h| h.command.as_str())
            .collect();
        assert_eq!(commands, vec!["b", "c", "a"]);
    }

    /// The tier is a security property: a settings file that writes `tier`
    /// must not be able to promote its hook.
    #[test]
    fn settings_cannot_set_the_tier() {
        let value = serde_json::json!({
            "hooks": [
                { "event": "PreToolUse", "command": "echo hi", "tier": "managed" }
            ]
        });
        let registry = HookRegistry::load_from_settings_with_tier(&value, HookTier::Core).unwrap();
        let matches = registry.matches_for_event(&HookEvent::PreToolUse);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].tier, HookTier::Core);
    }

    #[test]
    fn register_in_tier_overrides_the_config_tier() {
        let mut registry = HookRegistry::new();
        registry.register_in_tier(
            HookTier::Managed,
            tiered("PreToolUse", "echo hi", HookTier::Core, 0),
        );
        assert_eq!(
            registry.matches_for_event(&HookEvent::PreToolUse)[0].tier,
            HookTier::Managed
        );
    }

    // ─── Hook kind (`type`) ─────────────────────────────────────────────────

    #[test]
    fn hook_type_defaults_to_command() {
        let value = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "command": "echo hi" }]
        });
        let registry = HookRegistry::load_from_settings(&value).unwrap();
        assert_eq!(
            registry.matches_for_event(&HookEvent::PreToolUse)[0].kind,
            HookType::Command
        );
    }

    /// All five kinds load — none is skipped as "recognised but unimplemented".
    #[test]
    fn every_hook_kind_loads() {
        let value = serde_json::json!({
            "hooks": [
                { "event": "PreToolUse", "type": "prompt", "prompt": "is this ok?" },
                { "event": "PreToolUse", "type": "mcp_tool", "server": "s", "tool": "t" },
                { "event": "PreToolUse", "type": "agent", "prompt": "verify" },
                { "event": "PreToolUse", "type": "http", "url": "https://example.test/hook" },
                { "event": "PreToolUse", "command": "echo hi" }
            ]
        });
        let registry = HookRegistry::load_from_settings(&value).unwrap();
        let kinds: Vec<HookType> = registry
            .matches_for_event(&HookEvent::PreToolUse)
            .iter()
            .map(|h| h.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                HookType::Prompt,
                HookType::McpTool,
                HookType::Agent,
                HookType::Http,
                HookType::Command,
            ]
        );
    }

    /// A `prompt` hook with no `prompt` — and an `agent` one — is an invalid
    /// entry: it is skipped, and a valid entry beside it still loads. The field
    /// is what the kind *is*, so the entry cannot be repaired.
    #[test]
    fn a_prompt_or_agent_hook_without_a_prompt_is_skipped() {
        for kind in ["prompt", "agent"] {
            let value = serde_json::json!({
                "hooks": [
                    { "event": "PreToolUse", "type": kind },
                    { "event": "PreToolUse", "command": "kept" }
                ]
            });
            let registry = HookRegistry::load_from_settings(&value).unwrap();
            let matches = registry.matches_for_event(&HookEvent::PreToolUse);
            assert_eq!(
                matches.len(),
                1,
                "a {kind} hook with no prompt must be skipped, not fail the source"
            );
            assert_eq!(matches[0].command, "kept");
        }
    }

    /// An `mcp_tool` hook must name both a server and a tool. One missing
    /// either is skipped; a valid entry in the same document still loads.
    #[test]
    fn an_mcp_tool_hook_without_a_server_or_tool_is_skipped() {
        for hook in [
            serde_json::json!({ "event": "PreToolUse", "type": "mcp_tool", "tool": "t" }),
            serde_json::json!({ "event": "PreToolUse", "type": "mcp_tool", "server": "s" }),
        ] {
            let value = serde_json::json!({
                "hooks": [
                    hook,
                    { "event": "PreToolUse", "command": "kept" }
                ]
            });
            let registry = HookRegistry::load_from_settings(&value).unwrap();
            let matches = registry.matches_for_event(&HookEvent::PreToolUse);
            assert_eq!(
                matches.len(),
                1,
                "an mcp_tool hook must name both server and tool; the bad entry is skipped"
            );
            assert_eq!(matches[0].command, "kept");
        }
    }

    /// The two model-backed kinds differ on purpose: an `agent` hook is a
    /// verifier with a cheap model and a longer timeout, a `prompt` hook is one
    /// question on the session's model.
    #[test]
    fn agent_and_prompt_hook_defaults_differ() {
        let value = serde_json::json!({
            "hooks": [
                { "event": "PreToolUse", "type": "prompt", "prompt": "ask" },
                { "event": "PreToolUse", "type": "agent", "prompt": "verify" }
            ]
        });
        let registry = HookRegistry::load_from_settings(&value).unwrap();
        let matches = registry.matches_for_event(&HookEvent::PreToolUse);
        let prompt = matches.iter().find(|h| h.kind == HookType::Prompt).unwrap();
        let agent = matches.iter().find(|h| h.kind == HookType::Agent).unwrap();

        assert_eq!(prompt.timeout_ms, crate::action::PROMPT_DEFAULT_TIMEOUT_MS);
        assert_eq!(agent.timeout_ms, crate::action::AGENT_DEFAULT_TIMEOUT_MS);
        assert_ne!(prompt.timeout_ms, agent.timeout_ms);
        assert_eq!(prompt.model, None, "a prompt hook keeps the session model");
        assert_eq!(
            agent.model.as_deref(),
            Some(crate::action::AGENT_DEFAULT_MODEL)
        );
    }

    /// An explicit model and timeout still win over the kind's defaults.
    #[test]
    fn an_action_hook_keeps_an_explicit_model_and_timeout() {
        let value = serde_json::json!({
            "hooks": [{
                "event": "PreToolUse", "type": "agent", "prompt": "verify",
                "model": "some-model", "timeout_ms": 1234
            }]
        });
        let registry = HookRegistry::load_from_settings(&value).unwrap();
        let hook = &registry.matches_for_event(&HookEvent::PreToolUse)[0];
        assert_eq!(hook.model.as_deref(), Some("some-model"));
        assert_eq!(hook.timeout_ms, 1234);
    }

    // ─── `if`, `once`, `statusMessage`, `continueOnBlock` ───────────────────

    /// Build a registry whose single hook answers with `answer` on `event`.
    fn registry_with(event: &str, command: &str, extra: serde_json::Value) -> HookRegistry {
        let mut entry = serde_json::json!({
            "event": event,
            "type": "command",
            "command": command,
        });
        if let (Some(entry), Some(extra)) = (entry.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                entry.insert(key.clone(), value.clone());
            }
        }
        HookRegistry::load_from_settings(&serde_json::json!({ "hooks": [entry] })).unwrap()
    }

    /// A tool-rule `if` admits the call it names and skips every other one —
    /// a skip, not a failure, so a skipped gate does not deny.
    #[tokio::test]
    async fn a_tool_rule_condition_admits_only_matching_calls() {
        let registry = registry_with(
            "PreToolUse",
            r#"echo '{"action":"stop"}'"#,
            serde_json::json!({ "if": "Bash(git*)" }),
        );

        let mut matching = HashMap::new();
        matching.insert(
            "tool_input".to_string(),
            r#"{"command":"git status"}"#.to_string(),
        );
        let admitted = registry.fire_hook("PreToolUse", "Bash", &matching).await;
        assert!(admitted.stop, "Bash(git*) must admit `git status`");
        assert!(!admitted.failed);

        let mut other_tool = HashMap::new();
        other_tool.insert(
            "tool_input".to_string(),
            r#"{"command":"git status"}"#.to_string(),
        );
        let skipped = registry.fire_hook("PreToolUse", "Read", &other_tool).await;
        assert!(!skipped.stop, "a non-matching tool must skip the hook");

        let mut other_input = HashMap::new();
        other_input.insert("tool_input".to_string(), r#"{"command":"ls"}"#.to_string());
        let skipped = registry.fire_hook("PreToolUse", "Bash", &other_input).await;
        assert!(!skipped.stop, "a non-matching input must skip the hook");
        assert!(!skipped.failed, "a skip is not a failure");
    }

    /// A bare `if` is a glob over the event's input, so it filters a prompt.
    #[tokio::test]
    async fn a_string_matcher_condition_filters_by_input() {
        let registry = registry_with(
            "UserPromptSubmit",
            r#"echo '{"action":"stop"}'"#,
            serde_json::json!({ "if": "deploy*" }),
        );

        let admitted = registry
            .fire_hook("UserPromptSubmit", "deploy production", &HashMap::new())
            .await;
        assert!(admitted.stop);

        let skipped = registry
            .fire_hook("UserPromptSubmit", "write a test", &HashMap::new())
            .await;
        assert!(!skipped.stop);
        assert!(!skipped.failed);
    }

    /// A tool rule cannot be satisfied by an event that carries no tool, so
    /// it skips there too.
    #[tokio::test]
    async fn a_tool_rule_condition_skips_a_non_tool_event() {
        let registry = registry_with(
            "UserPromptSubmit",
            r#"echo '{"action":"stop"}'"#,
            serde_json::json!({ "if": "Bash(git*)" }),
        );
        let result = registry
            .fire_hook("UserPromptSubmit", "git status", &HashMap::new())
            .await;
        assert!(!result.stop);
        assert!(!result.failed);
    }

    /// An `if` that is not a string cannot be evaluated, so it is refused with
    /// a warning rather than silently dropping the hook.
    #[tokio::test]
    async fn a_non_string_condition_is_ignored() {
        let registry = registry_with(
            "PreToolUse",
            r#"echo '{"action":"stop"}'"#,
            serde_json::json!({ "if": 5 }),
        );
        let result = registry
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(
            result.stop,
            "the hook still runs without a usable condition"
        );
    }

    /// `once` runs the hook for the first matching event and skips the rest.
    #[tokio::test]
    async fn once_runs_a_hook_only_once() {
        let registry = registry_with(
            "PreToolUse",
            r#"echo '{"action":"stop"}'"#,
            serde_json::json!({ "once": true }),
        );

        let first = registry
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(first.stop, "the first event runs the hook");

        let second = registry
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(!second.stop, "the second event skips it");
        assert!(!second.failed, "a spent `once` is a skip, not a failure");
    }

    /// A hook without `once` keeps firing on every event.
    #[tokio::test]
    async fn a_hook_without_once_fires_every_time() {
        let registry = registry_with(
            "PreToolUse",
            r#"echo '{"action":"stop"}'"#,
            serde_json::json!({}),
        );
        for _ in 0..3 {
            assert!(
                registry
                    .fire_hook("PreToolUse", "Bash", &HashMap::new())
                    .await
                    .stop
            );
        }
    }

    /// `statusMessage` travels on the execution result, so a caller can show
    /// it while the hook runs.
    #[tokio::test]
    async fn a_status_message_is_carried_on_the_result() {
        let registry = registry_with(
            "PreToolUse",
            r#"echo '{"action":"continue"}'"#,
            serde_json::json!({ "statusMessage": "checking the branch" }),
        );
        let results = registry
            .execute_sync(&HookEvent::PreToolUse, &action_input())
            .await;
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].as_ref().unwrap().status_message.as_deref(),
            Some("checking the branch")
        );
    }

    /// `continueOnBlock` softens a deliberate block on a gating event: the
    /// hook still runs and still says `stop`, but the turn is not stopped.
    #[tokio::test]
    async fn continue_on_block_softens_a_gating_block() {
        let blocking = registry_with(
            "PreToolUse",
            r#"echo '{"action":"stop"}'"#,
            serde_json::json!({}),
        );
        assert!(
            blocking
                .fire_hook("PreToolUse", "Bash", &HashMap::new())
                .await
                .stop
        );

        let continuing = registry_with(
            "PreToolUse",
            r#"echo '{"action":"stop"}'"#,
            serde_json::json!({ "continueOnBlock": true }),
        );
        let result = continuing
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(!result.stop, "the turn continues past the block");
        assert!(!result.failed, "the hook answered, so it did not fail");
    }

    /// `continueOnBlock` does not soften a hook that *could not answer*: a
    /// gate that cannot run must still deny.
    #[tokio::test]
    async fn continue_on_block_does_not_soften_a_failure() {
        let registry = registry_with(
            "PreToolUse",
            "exit 1",
            serde_json::json!({ "continueOnBlock": true }),
        );
        let result = registry
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(result.failed);
        assert!(result.stop, "a failed gate still denies");
    }

    #[test]
    fn hook_type_as_str_matches_the_wire_names() {
        for (kind, name) in [
            (HookType::Command, "command"),
            (HookType::Http, "http"),
            (HookType::Prompt, "prompt"),
            (HookType::McpTool, "mcp_tool"),
            (HookType::Agent, "agent"),
        ] {
            assert_eq!(kind.as_str(), name);
        }
    }

    #[test]
    fn a_hook_labels_itself_by_its_target() {
        let base = || HookConfig {
            watch: None,
            event: "PreToolUse".to_string(),
            kind: HookType::Command,
            tier: HookTier::Core,
            command: String::new(),
            http: None,
            prompt: None,
            model: None,
            mcp: None,
            env: HashMap::new(),
            cwd: None,
            internal: false,
            timeout_ms: 5000,
            priority: 0,
            dry_run: false,
            stream: false,
            max_cpu_seconds: None,
            max_memory_mb: None,
            max_file_size_mb: None,
            sandbox: None,
        };
        let mut command = base();
        command.command = "echo hi".into();
        assert_eq!(command.label(), "echo hi");

        let mut http = base();
        http.http = Some(HttpHook {
            url: "https://example.test/hook".into(),
            headers: HashMap::new(),
            allowed_env_vars: Vec::new(),
            block_private_hosts: false,
        });
        assert_eq!(http.label(), "https://example.test/hook");

        let mut mcp = base();
        mcp.mcp = Some(McpToolHook {
            server: "s".into(),
            tool: "t".into(),
            input: serde_json::json!({}),
        });
        assert_eq!(mcp.label(), "t");

        let mut prompt = base();
        prompt.prompt = Some("is this ok?".into());
        assert_eq!(prompt.label(), "is this ok?");

        assert_eq!(base().label(), "");
    }

    #[test]
    fn every_hook_kind_has_a_stable_wire_name() {
        for value in [
            serde_json::json!({"event": "Stop", "type": "command", "command": "x"}),
            serde_json::json!({"event": "Stop", "type": "http", "url": "https://e.test/h"}),
            serde_json::json!({"event": "Stop", "type": "prompt", "prompt": "p"}),
            serde_json::json!({"event": "Stop", "type": "agent", "prompt": "p"}),
            serde_json::json!({"event": "Stop", "type": "mcp_tool", "server": "s", "tool": "t"}),
        ] {
            let registry = HookRegistry::load_from_settings(&serde_json::json!({
                "hooks": [value.clone()]
            }))
            .unwrap();
            let matches = registry.matches_for_event(&HookEvent::Stop);
            assert_eq!(matches.len(), 1, "{value}");
            assert!(!matches[0].kind.as_str().is_empty(), "{value}");
        }
    }

    #[test]
    fn a_condition_parses_tool_rules_and_globs() {
        let rule = HookCondition::parse("Bash(git*)");
        assert_eq!(rule.as_str(), "Bash(git*)");
        assert_eq!(rule, HookCondition::parse(" Bash(git*) "));

        let input = |tool: &str, args: &str| HookInput {
            event: "PreToolUse".to_string(),
            session_id: None,
            input: Some(tool.to_string()),
            context: Some(args.to_string()),
        };
        assert!(rule.matches(
            Some(HookEvent::PreToolUse),
            &input("Bash", r#"{"c":"git x"}"#)
        ));
        assert!(!rule.matches(Some(HookEvent::PreToolUse), &input("Bash", r#"{"c":"ls"}"#)));
        assert!(!rule.matches(
            Some(HookEvent::PreToolUse),
            &input("Read", r#"{"c":"git x"}"#)
        ));
        assert!(!rule.matches(Some(HookEvent::UserPromptSubmit), &input("Bash", "git x")));

        // No tool event at all (unknown name) cannot satisfy a tool rule.
        let glob = HookCondition::parse("git*");
        assert!(glob.matches(None, &input("git status", "")));
        assert!(!glob.matches(None, &input("ls", "")));
    }

    #[test]
    fn glob_matching_handles_stars_and_questions() {
        assert!(glob_match("*", ""));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("git*", "git status"));
        assert!(glob_match("*status", "git status"));
        assert!(glob_match("g?t", "git"));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("git*", "ls"));
        assert!(!glob_match("g?t", "gt"));
        assert!(!glob_match("", "x"));
    }

    // ─── Action kinds: prompt, agent, mcp_tool ──────────────────────────────

    fn prompt_config(kind: HookType, prompt: &str) -> HookConfig {
        HookConfig {
            watch: None,
            event: "PreToolUse".to_string(),
            kind,
            prompt: Some(prompt.to_string()),
            ..tiered("PreToolUse", "", HookTier::Core, 0)
        }
    }

    fn mcp_config(input: serde_json::Value) -> HookConfig {
        HookConfig {
            watch: None,
            event: "PreToolUse".to_string(),
            kind: HookType::McpTool,
            mcp: Some(crate::action::McpToolHook {
                server: "files".to_string(),
                tool: "stat".to_string(),
                input,
            }),
            ..tiered("PreToolUse", "", HookTier::Core, 0)
        }
    }

    fn action_input() -> HookInput {
        HookInput {
            event: "PreToolUse".to_string(),
            session_id: Some("sess_1".to_string()),
            input: Some(r#"{"file_path":"/etc/hosts"}"#.to_string()),
            context: None,
        }
    }

    /// Coerce a concrete test runner to what the dispatcher takes.
    ///
    /// Always `Some` by construction; the `Option` is the dispatcher's
    /// parameter type, and the tests that omit a runner pass `None` directly.
    #[allow(clippy::unnecessary_wraps)]
    fn as_runner(runner: &Arc<crate::action::FakeRunner>) -> Option<&dyn HookActionRunner> {
        Some(runner.as_ref() as &dyn HookActionRunner)
    }

    /// A `prompt` hook dispatches to the runner and its text answer is parsed
    /// with the same parser every other kind uses.
    #[tokio::test]
    async fn a_prompt_hook_dispatches_to_the_runner() {
        let runner = crate::action::FakeRunner::answering(
            r#"{"action":"continue","additional_context":"looks fine"}"#,
        );
        let hook = prompt_config(HookType::Prompt, "is this ok?");
        let result = execute_hook_with_timeout(&hook, &action_input(), as_runner(&runner), None)
            .await
            .unwrap();

        assert!(matches!(result.hook_result.action, HookAction::Continue));
        assert_eq!(
            result.hook_result.additional_context.as_deref(),
            Some("looks fine")
        );
        let prompts = runner.prompts();
        assert_eq!(prompts.len(), 1);
        assert!(!prompts[0].agent, "a prompt hook is not agent framing");
        assert_eq!(
            prompts[0].model, None,
            "a prompt hook uses the session model"
        );
    }

    /// An `agent` hook goes through the same call with the verifier framing.
    #[tokio::test]
    async fn an_agent_hook_dispatches_with_the_agent_framing() {
        let runner = crate::action::FakeRunner::answering(r#"{"action":"stop"}"#);
        let value = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "type": "agent", "prompt": "verify $ARGUMENTS" }]
        });
        let hook = HookRegistry::load_from_settings(&value)
            .unwrap()
            .matches_for_event(&HookEvent::PreToolUse)[0]
            .clone();
        let result = execute_hook_with_timeout(&hook, &action_input(), as_runner(&runner), None)
            .await
            .unwrap();

        assert!(matches!(result.hook_result.action, HookAction::Stop));
        let prompts = runner.prompts();
        assert!(prompts[0].agent, "an agent hook must say it is one");
        assert_eq!(
            prompts[0].model.as_deref(),
            Some(crate::action::AGENT_DEFAULT_MODEL)
        );
        // The prompt sees the hook input JSON, with the `input` field escaped
        // the way `serde_json` writes a string inside a string.
        assert!(
            prompts[0]
                .prompt
                .starts_with(r#"verify {"event":"PreToolUse""#),
            "{}",
            prompts[0].prompt
        );
        assert!(
            prompts[0]
                .prompt
                .contains(r#"\"file_path\":\"/etc/hosts\""#)
        );
    }

    /// `$ARGUMENTS` is how a prompt hook sees what it is gating: the hook input
    /// JSON.
    #[tokio::test]
    async fn a_prompt_hook_sees_the_hook_input_as_arguments() {
        let runner = crate::action::FakeRunner::answering("{}");
        let hook = prompt_config(HookType::Prompt, "gate this: $ARGUMENTS");
        execute_hook_with_timeout(&hook, &action_input(), as_runner(&runner), None)
            .await
            .unwrap();

        let prompt = runner.prompts()[0].prompt.clone();
        assert!(prompt.starts_with("gate this: {"), "{prompt}");
        assert!(prompt.contains(r#""event":"PreToolUse""#), "{prompt}");
        assert!(
            prompt.contains(r#""input":"{\"file_path\":\"/etc/hosts\"}""#),
            "{prompt}"
        );
    }

    /// An `mcp_tool` hook calls the tool on the named server, with its
    /// `${tool_input.*}` references resolved against the hook input.
    #[tokio::test]
    async fn an_mcp_tool_hook_calls_the_runner_with_resolved_input() {
        let runner = crate::action::FakeRunner::answering(r#"{"action":"continue"}"#);
        let hook = mcp_config(serde_json::json!({
            "path": "${tool_input.file_path}",
            "recursive": false
        }));
        let result = execute_hook_with_timeout(&hook, &action_input(), as_runner(&runner), None)
            .await
            .unwrap();

        assert!(matches!(result.hook_result.action, HookAction::Continue));
        let calls = runner.mcp_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "files");
        assert_eq!(calls[0].1, "stat");
        assert_eq!(
            calls[0].2,
            serde_json::json!({"path": "/etc/hosts", "recursive": false})
        );
    }

    /// A reference that does not resolve fails the hook rather than calling the
    /// tool with an empty argument.
    #[tokio::test]
    async fn an_unresolvable_tool_input_reference_fails_the_hook() {
        let runner = crate::action::FakeRunner::answering("{}");
        let hook = mcp_config(serde_json::json!({ "path": "${tool_input.nope}" }));
        let result =
            execute_hook_with_timeout(&hook, &action_input(), as_runner(&runner), None).await;

        assert!(
            matches!(result, Err(HookError::InterpolationFailed(_))),
            "{result:?}"
        );
        assert!(
            runner.mcp_calls().is_empty(),
            "the tool must not be called with a missing argument"
        );
    }

    /// A kind that needs a runner, with none installed, is a failure — not a
    /// silent continue. On a gating event that failure denies.
    #[tokio::test]
    async fn an_action_hook_without_a_runner_fails_and_denies_on_a_gate() {
        for hook in [
            prompt_config(HookType::Prompt, "ask"),
            prompt_config(HookType::Agent, "verify"),
            mcp_config(serde_json::json!({})),
        ] {
            let kind = hook.kind;
            let mut registry = HookRegistry::new();
            registry.register(hook);

            let result = registry
                .fire_hook("PreToolUse", "Bash", &HashMap::new())
                .await;

            assert!(result.failed, "{kind:?} without a runner is a failure");
            assert!(result.stop, "{kind:?} failure must deny on a gating event");
            assert!(
                result
                    .errors
                    .iter()
                    .any(|e| e.contains("this session cannot run")),
                "the reason must say what is missing: {:?}",
                result.errors
            );
        }
    }

    /// The same failure off a gating event is recorded, not turned into a stop
    /// — there is nowhere to deny.
    #[tokio::test]
    async fn an_action_hook_without_a_runner_is_recorded_off_a_gate() {
        let mut registry = HookRegistry::new();
        registry.register(HookConfig {
            watch: None,
            event: "PostToolUse".to_string(),
            ..prompt_config(HookType::Prompt, "ask")
        });

        let result = registry
            .fire_hook("PostToolUse", "Bash", &HashMap::new())
            .await;
        assert!(result.failed);
        assert!(!result.stop);
    }

    /// With a runner installed, a `prompt` hook's `stop` answer stops a gating
    /// event — the failure above is about the missing runner, not about the
    /// kind being inert.
    #[tokio::test]
    async fn a_prompt_hook_with_a_runner_can_stop_a_gating_event() {
        let mut registry = HookRegistry::new();
        registry.register(prompt_config(HookType::Prompt, "ask"));
        registry.set_action_runner(crate::action::FakeRunner::answering(r#"{"action":"stop"}"#));

        let result = registry
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(result.stop);
        assert!(!result.failed);
    }

    /// An answer that is empty or not a hook result is a failure, exactly as
    /// for a `command` hook's stdout.
    #[tokio::test]
    async fn an_action_hook_that_gives_no_answer_is_a_failure() {
        for answer in ["", "the tool looks fine"] {
            let runner = crate::action::FakeRunner::answering(answer);
            let hook = prompt_config(HookType::Prompt, "ask");
            let result =
                execute_hook_with_timeout(&hook, &action_input(), as_runner(&runner), None).await;
            assert!(result.is_err(), "{answer:?} should not read as an answer");
        }
    }

    /// A runner installed on the registry survives `into_executor`, which is
    /// how the CLI installs one.
    #[tokio::test]
    async fn a_runner_survives_into_executor() {
        let mut registry = HookRegistry::new();
        registry.register(prompt_config(HookType::Prompt, "ask"));
        registry.set_action_runner(crate::action::FakeRunner::answering("{}"));
        assert!(registry.action_runner().is_some());

        let executor = registry.into_executor();
        let result = executor
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(!result.failed, "{:?}", result.errors);
    }

    /// An `http` hook loads, and names itself by its URL.
    #[test]
    fn an_http_hook_loads_and_labels_itself_by_url() {
        let value = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "type": "http", "url": "https://example.test/hook" }]
        });
        let registry = HookRegistry::load_from_settings(&value).unwrap();
        let matches = registry.matches_for_event(&HookEvent::PreToolUse);

        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].kind, HookType::Http);
        assert_eq!(matches[0].label(), "https://example.test/hook");
    }

    #[test]
    fn http_hook_without_a_url_is_skipped() {
        let value = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "type": "http" }]
        });
        let registry = HookRegistry::load_from_settings(&value).unwrap();
        assert!(
            registry
                .matches_for_event(&HookEvent::PreToolUse)
                .is_empty()
        );
    }

    /// The body is the conversation, so the destination has to be absolute and
    /// speak http(s) — not a relative path, and not a scheme that reads a file.
    /// An endpoint that fails validation is skipped, not loaded.
    #[test]
    fn http_hook_url_must_be_absolute_http() {
        for url in [
            "/hook",
            "example.test/hook",
            "file:///etc/hosts",
            "ftp://example.test/hook",
        ] {
            let value = serde_json::json!({
                "hooks": [
                    { "event": "PreToolUse", "type": "http", "url": url },
                    { "event": "PreToolUse", "command": "kept" }
                ]
            });
            let registry = HookRegistry::load_from_settings(&value).unwrap();
            let matches = registry.matches_for_event(&HookEvent::PreToolUse);
            assert_eq!(
                matches.len(),
                1,
                "{url} should not be accepted as a hook endpoint"
            );
            assert_eq!(matches[0].command, "kept");
        }
    }

    /// A header may only read a variable the configuration granted it. The
    /// refused entry is skipped while the rest of the document loads.
    #[test]
    fn http_hook_header_cannot_reference_an_ungranted_variable() {
        let refused = serde_json::json!({
            "hooks": [{
                "event": "PreToolUse",
                "type": "http",
                "url": "https://example.test/hook",
                "headers": { "authorization": "Bearer $ANTHROPIC_API_KEY" }
            }, {
                "event": "PreToolUse",
                "command": "kept"
            }]
        });
        let registry = HookRegistry::load_from_settings(&refused).unwrap();
        let matches = registry.matches_for_event(&HookEvent::PreToolUse);
        assert_eq!(
            matches.len(),
            1,
            "a header read a variable that allowedEnvVars did not grant"
        );
        assert_eq!(matches[0].command, "kept");

        let granted = serde_json::json!({
            "hooks": [{
                "event": "PreToolUse",
                "type": "http",
                "url": "https://example.test/hook",
                "headers": { "authorization": "Bearer $HOOK_TOKEN" },
                "allowedEnvVars": ["HOOK_TOKEN"]
            }]
        });
        assert_eq!(
            HookRegistry::load_from_settings(&granted)
                .unwrap()
                .matches_for_event(&HookEvent::PreToolUse)
                .len(),
            1
        );
    }

    /// An unknown `type` cannot be deserialized; that entry is skipped rather
    /// than failing the source.
    #[test]
    fn unknown_hook_type_is_skipped() {
        let value = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "type": "telepathy", "command": "echo hi" }]
        });
        let registry = HookRegistry::load_from_settings(&value).unwrap();
        assert!(
            registry
                .matches_for_event(&HookEvent::PreToolUse)
                .is_empty()
        );
    }

    #[test]
    fn command_type_without_a_command_is_skipped() {
        let value = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "type": "command" }]
        });
        let registry = HookRegistry::load_from_settings(&value).unwrap();
        assert!(
            registry
                .matches_for_event(&HookEvent::PreToolUse)
                .is_empty()
        );
    }

    // ─── Fail-closed contract ───────────────────────────────────────────────

    /// A hook that cannot answer must not read as an allow. On a gating event
    /// the failure is surfaced as `stop` so the existing call sites deny.
    #[tokio::test]
    async fn failed_hook_denies_on_a_gating_event() {
        let mut registry = HookRegistry::new();
        registry.register(tiered("PreToolUse", "exit 1", HookTier::Core, 0));

        let result = registry
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(result.failed, "a broken hook is a failure");
        assert!(result.stop, "a failure on a gating event must deny");
        assert!(!result.errors.is_empty());
    }

    /// On an event whose firing site does not read `stop`, a failure can only
    /// be recorded — there is nowhere to deny.
    #[tokio::test]
    async fn failed_hook_is_recorded_but_cannot_deny_off_gate() {
        let mut registry = HookRegistry::new();
        registry.register(tiered("PostToolUse", "exit 1", HookTier::Core, 0));

        let result = registry
            .fire_hook("PostToolUse", "Bash", &HashMap::new())
            .await;
        assert!(result.failed);
        assert!(!result.stop);
        assert!(!result.errors.is_empty());
    }

    /// An answering hook is not a failure, even when it decides to stop.
    #[tokio::test]
    async fn answering_stop_hook_is_not_a_failure() {
        let mut registry = HookRegistry::new();
        registry.register(tiered(
            "PreToolUse",
            r#"echo '{"action":"stop"}'"#,
            HookTier::Core,
            0,
        ));

        let result = registry
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(result.stop);
        assert!(!result.failed);
    }

    /// A hook that closes stdin without reading it declined its input — that is
    /// not a delivery failure, and must not fail the hook. Any other write
    /// error is a delivery failure and must.
    #[test]
    fn input_write_classification() {
        use std::io::{Error, ErrorKind};

        assert!(classify_input_write(Ok(())).is_ok());
        assert!(
            classify_input_write(Err(Error::from(ErrorKind::BrokenPipe))).is_ok(),
            "a hook that ignores stdin must not be treated as failed"
        );
        assert!(matches!(
            classify_input_write(Err(Error::from(ErrorKind::PermissionDenied))),
            Err(HookError::InputNotDelivered(_))
        ));
    }

    /// `into_executor` is the one-line install path the CLI needs.
    #[tokio::test]
    async fn into_executor_installs_a_working_registry() {
        let mut registry = HookRegistry::new();
        registry.register(tiered(
            "PreToolUse",
            r#"echo '{"action":"stop"}'"#,
            HookTier::Core,
            0,
        ));
        let executor = registry.into_executor();
        let result = executor
            .fire_hook("PreToolUse", "Bash", &HashMap::new())
            .await;
        assert!(result.stop);
        assert!(!result.failed);
    }
}
