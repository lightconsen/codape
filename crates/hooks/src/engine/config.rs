//! The hook configuration model: tiers, types, conditions, the raw
//! settings.json shape, and the conversion from raw to typed configuration.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::action::McpToolHook;
use crate::engine::HookInput;
use crate::events::{HookError, HookEvent};
use crate::sandbox::HookSandboxConfig;

// ─── Hook Configuration ─────────────────────────────────────────────────────

/// Which trust tier a hook belongs to.
///
/// Hooks are matched in tier order — managed first, then plugin, then core —
/// and only priority breaks ties *within* a tier. The tier is a security
/// property, not cosmetics: the chain order decides which hook gets to speak
/// first, and a later tier cannot pre-empt an earlier one.
///
/// A hook's tier is assigned by the code that loads it, from *where the
/// settings came from* — never from a field a repository can write. A
/// repository-controlled `settings.json` can therefore never promote one of its
/// hooks into the `Managed` tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookTier {
    /// Managed policy hooks — highest trust, run first. Loaded only from an
    /// administrator-controlled source.
    Managed,
    /// Plugin-provided hooks.
    Plugin,
    /// Built-in and user/project settings hooks — the default tier.
    #[default]
    Core,
}

/// What kind of action a hook takes when it fires.
///
/// All five kinds the reference has are implemented. `command` and `http` are
/// self-contained; `prompt`, `agent`, and `mcp_tool` need a client the hooks
/// crate does not own, so they run through a
/// [`HookActionRunner`](crate::action::HookActionRunner) the session installs — and are a failure, not a skip,
/// when none is installed (`HookError::MissingActionRunner`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookType {
    /// Run a shell command.
    #[default]
    Command,
    /// Call an HTTP endpoint.
    Http,
    /// Ask a model one question; its text answer is the hook's answer.
    Prompt,
    /// Call an MCP tool; its result is the hook's answer.
    McpTool,
    /// Ask a model as a verifier, with a cheap model and a longer timeout.
    Agent,
}

impl HookType {
    /// The wire name used in settings, matching Claude's `type` values.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Http => "http",
            Self::Prompt => "prompt",
            Self::McpTool => "mcp_tool",
            Self::Agent => "agent",
        }
    }
}

/// The target of an `http` hook.
///
/// The hook input is POSTed to [`url`](Self::url), and the response body is
/// read as the hook's answer — the same JSON a `command` hook prints on stdout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpHook {
    /// Where the hook input is POSTed.
    ///
    /// Only an absolute `http`/`https` URL: the body is the conversation, so
    /// the destination has to be named outright rather than resolved through a
    /// relative path or a scheme that points at a local file.
    pub url: String,
    /// Extra request headers.
    ///
    /// A value may reference an environment variable as `$NAME` or `${NAME}`,
    /// but only a name [`allowed_env_vars`](Self::allowed_env_vars) grants.
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// The environment variables a header value may reference.
    ///
    /// A configuration that references anything else is refused at load, so a
    /// hook cannot read out a variable simply by naming it.
    #[serde(default)]
    pub allowed_env_vars: Vec<String>,
    /// Refuse an endpoint whose host resolves to localhost or a private range.
    ///
    /// Off by default: a local hook endpoint is an ordinary thing to want. On,
    /// it stops a configuration from reaching a cloud metadata service or an
    /// internal host through the hook's request.
    #[serde(default)]
    pub block_private_hosts: bool,
}

impl HttpHook {
    /// Check the URL and the header references.
    ///
    /// # Errors
    ///
    /// Returns the reason the hook cannot be used as configured.
    pub fn validate(&self) -> Result<(), HookError> {
        codape_core::hook_security::UrlValidator::new()
            .validate(&self.url)
            .map_err(|e| HookError::InvalidHttpHook(e.to_string()))?;

        for (header, value) in &self.headers {
            for name in codape_core::hook_security::env_var_references(value) {
                if !self.allowed_env_vars.contains(&name) {
                    return Err(HookError::InvalidHttpHook(format!(
                        "header '{header}' references ${name}, which is not in allowedEnvVars"
                    )));
                }
            }
        }

        Ok(())
    }
}

/// Configuration for a single hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookConfig {
    /// Event(s) this hook responds to.
    pub event: String,
    /// What kind of action this hook takes.
    ///
    /// Serialized as `type`, matching Claude's discriminator. Absent means
    /// [`HookType::Command`].
    #[serde(rename = "type", default)]
    pub kind: HookType,
    /// Command to execute (required for [`HookType::Command`]).
    ///
    /// Empty for an [`HookType::Http`] hook — the loader fills in exactly one
    /// of the two targets per kind. [`label`](Self::label) is what a log line
    /// should use.
    pub command: String,
    /// Where an `http` hook sends its input (required for [`HookType::Http`]).
    #[serde(default)]
    pub http: Option<HttpHook>,
    /// The prompt a `prompt` or `agent` hook sends (required for both kinds).
    ///
    /// `$ARGUMENTS` (or `${ARGUMENTS}`) is replaced with the hook input JSON
    /// before the query is made.
    #[serde(default)]
    pub prompt: Option<String>,
    /// The model a `prompt` or `agent` hook uses.
    ///
    /// `None` for a `prompt` hook means "the session's default". An `agent`
    /// hook always carries one — the loader fills in
    /// [`AGENT_DEFAULT_MODEL`](crate::action::AGENT_DEFAULT_MODEL) when the
    /// configuration names none.
    #[serde(default)]
    pub model: Option<String>,
    /// The MCP tool an `mcp_tool` hook calls (required for [`HookType::McpTool`]).
    #[serde(default)]
    pub mcp: Option<McpToolHook>,
    /// Optional environment variables to inject.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Optional working directory for the hook.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Whether this is an internal hook (not user-configured).
    #[serde(default)]
    pub internal: bool,
    /// Timeout in milliseconds (default 5000).
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    /// Execution priority (higher runs first, default 0).
    #[serde(default)]
    pub priority: u32,
    /// If true, execute but ignore stop decisions (for testing).
    #[serde(default)]
    pub dry_run: bool,
    /// Whether this hook speaks the bidirectional streaming protocol.
    ///
    /// `false` (the default) is the historical one-way contract: the host
    /// writes the input and **closes stdin**, so a hook that reads stdin to
    /// EOF sees the end. `true` keeps stdin open for `response` and `cancel`
    /// messages; a hook that emits `request` needs it.
    #[serde(default)]
    pub stream: bool,
    /// Maximum CPU seconds for the hook subprocess (None = unlimited).
    #[serde(default)]
    pub max_cpu_seconds: Option<u64>,
    /// Maximum memory (MB) for the hook subprocess (None = unlimited).
    #[serde(default)]
    pub max_memory_mb: Option<u64>,
    /// Maximum output file size (MB) for the hook subprocess (None = unlimited).
    #[serde(default)]
    pub max_file_size_mb: Option<u64>,
    /// OS-level filesystem and network confinement for this hook.
    ///
    /// `None` means the default policy: read the workspace, home/config and
    /// system roots; write the workspace and temp directories; no network.
    /// The sandbox is applied in addition to the resource limits above and
    /// only to `command` hooks, since it is a subprocess concern.
    ///
    /// A per-hook policy can extend the paths, permit the network, or opt out
    /// with `enabled: false`. On a platform that cannot enforce confinement a
    /// gating hook fails closed unless it opts out; see
    /// [`HOOK_SANDBOX_ENV`](crate::HOOK_SANDBOX_ENV).
    #[serde(default)]
    pub sandbox: Option<HookSandboxConfig>,
    /// Absolute paths a `FileChanged` hook wants observed.
    ///
    /// A settings entry may write `watch` as a single path string or an array
    /// of paths. The host watches them in addition to the settings files; see
    /// [`HookRegistry::watch_paths`](crate::engine::HookRegistry::watch_paths). Relative paths are refused as a whole
    /// field with a warning: they would be resolved against whatever working
    /// directory the watcher happens to have.
    #[serde(default, deserialize_with = "deserialize_watch")]
    pub watch: Option<Vec<String>>,
    /// Trust tier — assigned by the loader, never read from settings.
    ///
    /// `#[serde(skip)]` is deliberate: a settings file that writes `tier` must
    /// not be able to promote its own hook into a higher-trust tier.
    #[serde(skip, default)]
    pub tier: HookTier,
}

pub(super) const fn default_timeout() -> u64 {
    5000
}

impl HookConfig {
    /// What this hook should be called in a log line.
    ///
    /// A hook names itself by the target of its kind — its command, an `http`
    /// hook's URL, an `mcp_tool` hook's tool, a `prompt`/`agent` hook's prompt.
    /// `command` is empty for every kind but `command`, and a log line reading
    /// `hook_command=""` says nothing about which hook ran.
    #[must_use]
    pub fn label(&self) -> &str {
        if let Some(http) = self.http.as_ref() {
            return &http.url;
        }
        if !self.command.is_empty() {
            return &self.command;
        }
        if let Some(mcp) = self.mcp.as_ref() {
            return &mcp.tool;
        }
        self.prompt.as_deref().unwrap_or_default()
    }
}

// ─── Hook `if` condition ────────────────────────────────────────────────────

/// A hook's `if` condition: when the hook is allowed to run.
///
/// The reference's `if` is a tool rule — `"Bash(git*)"` — or a bare matcher.
/// Two forms are understood, and both are globs (`*` matches any run of
/// characters, `?` matches exactly one):
///
/// - `name(pattern)` — a **tool rule**. It admits only a tool event
///   ([`HookEvent::is_tool_event`]), and only when the tool's name matches
///   `name` and the tool's input matches `pattern`. `name` may itself be a
///   glob. The input is JSON, so `pattern` is tried against the serialized
///   form *and* against every string inside it — `Bash(git*)` matches the
///   command in `{"command":"git status"}`, not the braces.
/// - anything else — a **string matcher** over the event's input: the tool
///   name for a tool event, the prompt for `UserPromptSubmit`, and so on.
///
/// A condition that does not match is a *skip*, never an error: the hook
/// simply does not run for that event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookCondition {
    /// The configured spelling, kept for logging and round-tripping.
    raw: String,
    /// The tool name a `name(pattern)` rule requires, if this is a tool rule.
    tool: Option<String>,
    /// The glob a `name(pattern)` rule applies to the tool input.
    pattern: Option<String>,
}

impl HookCondition {
    /// Parse a configured `if` value.
    ///
    /// A value with no `name(...)` shape is a plain glob; a `name(...)` whose
    /// name is empty is treated as a plain glob too, so a typo degrades to a
    /// matcher rather than to a rule that silently never fires.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if let Some(open) = trimmed.find('(')
            && trimmed.ends_with(')')
            && trimmed.len() > open + 2
        {
            let tool = trimmed[..open].trim();
            if !tool.is_empty() {
                return Self {
                    raw: trimmed.to_string(),
                    tool: Some(tool.to_string()),
                    pattern: Some(trimmed[open + 1..trimmed.len() - 1].to_string()),
                };
            }
        }
        Self {
            raw: trimmed.to_string(),
            tool: None,
            pattern: None,
        }
    }

    /// The configured spelling.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Whether this condition admits `input` for `event`.
    ///
    /// `event` is `None` for an event name that does not parse; a tool rule
    /// cannot be satisfied then, and a plain matcher still can.
    #[must_use]
    pub fn matches(&self, event: Option<HookEvent>, input: &HookInput) -> bool {
        let subject = input.input.as_deref().unwrap_or("");
        match (&self.tool, &self.pattern) {
            (Some(tool), Some(pattern)) => {
                event.is_some_and(HookEvent::is_tool_event)
                    && glob_match(tool, subject)
                    && matches_tool_input(pattern, input.context.as_deref())
            }
            _ => glob_match(&self.raw, subject),
        }
    }
}

/// Whether `pattern` matches a tool's input.
///
/// The input is a JSON value, so the pattern is tried against the whole
/// serialized form and against every string it contains at any depth: a tool
/// rule names what the tool is *doing* (`Bash(git*)`), and the command sits
/// inside an object.
pub(super) fn matches_tool_input(pattern: &str, input: Option<&str>) -> bool {
    let Some(raw) = input else {
        return false;
    };
    if glob_match(pattern, raw) {
        return true;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    let mut strings = Vec::new();
    collect_json_strings(&value, &mut strings);
    strings.iter().any(|text| glob_match(pattern, text))
}

/// Collect every string in a JSON value, at any depth.
pub(super) fn collect_json_strings<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(text) => out.push(text),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_strings(item, out);
            }
        }
        serde_json::Value::Object(fields) => {
            for item in fields.values() {
                collect_json_strings(item, out);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

impl Serialize for HookCondition {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for HookCondition {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw))
    }
}

/// Match `text` against a glob with `*` (any run) and `?` (one character).
///
/// Iterative with backtracking: `star` remembers the last `*` and `mark` the
/// text it is currently trying to swallow, so the pattern never needs to
/// recurse.
pub(super) fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    // `None` until the first `*` is seen; then the pattern index after it and
    // the text position it must cover.
    let mut star: Option<(usize, usize)> = None;

    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some((pi + 1, ti));
            pi += 1;
        } else if let Some((after_star, mark)) = star {
            pi = after_star;
            ti = mark + 1;
            star = Some((after_star, ti));
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

// ─── Hook modifiers (settings-only behaviour) ───────────────────────────────

/// The behaviour modifiers a hook carries beyond its kind: the reference's
/// `if`, `once`, `statusMessage`, and `continueOnBlock`.
///
/// They live beside the [`HookConfig`] rather than inside it because they are
/// execution policy, not identity, and because they are settings-only: the
/// loader is the one place that can produce them, from a raw settings entry.
#[derive(Debug, Clone, Default)]
pub struct HookModifiers {
    /// Only run this hook when the condition matches.
    pub condition: Option<HookCondition>,
    /// Run this hook at most once per session/process.
    pub once: bool,
    /// Message to surface while the hook runs.
    pub status_message: Option<String>,
    /// On a gating event, let a deliberate block continue the turn instead of
    /// stopping it.
    ///
    /// This softens only an explicit `stop` from the hook. A hook that *could
    /// not answer* still fails closed: a gate that cannot run must not read as
    /// an allow, and `continueOnBlock` is about a decision, not about a
    /// missing one.
    pub continue_on_block: bool,
}

/// One configured hook: its identity and its execution policy.
#[derive(Debug, Clone)]
pub(super) struct HookEntry {
    pub(super) config: HookConfig,
    pub(super) modifiers: HookModifiers,
}

impl HookEntry {
    /// Whether this hook's `if` condition admits the event.
    pub(super) fn admits(&self, event: Option<HookEvent>, input: &HookInput) -> bool {
        self.modifiers
            .condition
            .as_ref()
            .is_none_or(|condition| condition.matches(event, input))
    }
}

// ─── Hook Settings (from settings.json) ─────────────────────────────────────

/// Parsed hook settings from the `hooks` field in settings.json.
#[derive(Debug, Clone, Deserialize)]
pub struct HookSettings {
    /// List of hook configurations.
    #[serde(default)]
    pub hooks: Vec<RawHookConfig>,
}

/// Extract the raw hook entries from either accepted document shape.
///
/// `Settings.hooks` in `codape-config` holds the bare array — the value under
/// the `hooks` key of `settings.json` — while a whole settings object is
/// `{"hooks": [...]}`. The install API accepts either so the caller does not
/// have to know which it has.
///
/// The entries stay as [`serde_json::Value`] on purpose: [`parse_settings_hooks`]
/// deserializes them one at a time so one malformed entry can be skipped
/// without discarding the rest of the document. Only a document that is
/// neither shape is a structural error.
///
/// [`parse_settings_hooks`]: HookRegistry::parse_settings_hooks
pub(super) fn settings_hook_entries(
    value: &serde_json::Value,
) -> Result<Vec<serde_json::Value>, HookError> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    match value {
        // `[...]` — the bare array, as `Settings.hooks` holds it.
        serde_json::Value::Array(entries) => Ok(entries.clone()),
        // `{"hooks": [...]}` — a whole settings object. An object with no
        // `hooks` key contributes nothing, matching `HookSettings`'s
        // `#[serde(default)]`.
        serde_json::Value::Object(map) => match map.get("hooks") {
            None => Ok(Vec::new()),
            Some(hooks) => Ok(serde_json::from_value::<Vec<serde_json::Value>>(
                hooks.clone(),
            )?),
        },
        // Neither shape: a scalar or boolean cannot be a hooks document. This
        // is a top-level shape error, not an entry-level one.
        _ => Err(HookError::JsonError(serde::de::Error::custom(
            "expected a hooks array or an object with a 'hooks' array",
        ))),
    }
}

/// Raw hook config as it appears in settings.json (more flexible field types).
#[derive(Debug, Clone, Deserialize)]
pub struct RawHookConfig {
    /// Event name or pattern.
    pub event: String,
    /// Hook kind (`type` in settings). Absent means `command`.
    #[serde(rename = "type", default)]
    pub kind: HookType,
    /// Command to run (required for the `command` kind).
    #[serde(default)]
    pub command: Option<String>,
    /// Where to POST the hook input (required for the `http` kind).
    #[serde(default)]
    pub url: Option<String>,
    /// Extra request headers for an `http` hook.
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
    /// The environment variables a header value may reference.
    #[serde(rename = "allowedEnvVars", default)]
    pub allowed_env_vars: Option<Vec<String>>,
    /// Refuse an `http` endpoint on localhost or a private range.
    #[serde(default)]
    pub block_private_hosts: Option<bool>,
    /// The prompt a `prompt` or `agent` hook sends.
    #[serde(default)]
    pub prompt: Option<String>,
    /// The model a `prompt` or `agent` hook uses.
    #[serde(default)]
    pub model: Option<String>,
    /// The MCP server an `mcp_tool` hook calls.
    #[serde(default)]
    pub server: Option<String>,
    /// The MCP tool an `mcp_tool` hook calls.
    #[serde(default)]
    pub tool: Option<String>,
    /// The tool input an `mcp_tool` hook passes.
    #[serde(default)]
    pub input: Option<serde_json::Value>,
    /// The condition that decides whether this hook runs.
    ///
    /// A string (`"Bash(git*)"`, `"Edit"`); see [`HookCondition`]. A value that
    /// is not a string cannot be evaluated and is refused with a warning —
    /// this is the one field that can still be impossible.
    #[serde(rename = "if", default)]
    pub if_condition: Option<serde_json::Value>,
    /// Run the hook at most once per session/process.
    #[serde(default)]
    pub once: Option<bool>,
    /// A message surfaced while the hook runs.
    #[serde(rename = "statusMessage", default)]
    pub status_message: Option<String>,
    /// Let a deliberate block on a gating event continue the turn.
    #[serde(rename = "continueOnBlock", default)]
    pub continue_on_block: Option<bool>,
    /// Environment variables to inject.
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    /// Working directory.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Whether internal.
    #[serde(default)]
    pub internal: Option<bool>,
    /// Timeout in ms.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Execution priority.
    #[serde(default)]
    pub priority: Option<u32>,
    /// Dry-run mode.
    #[serde(default)]
    pub dry_run: Option<bool>,
    /// Whether this hook speaks the bidirectional streaming protocol.
    #[serde(default)]
    pub stream: Option<bool>,
    /// Max CPU seconds.
    #[serde(default)]
    pub max_cpu_seconds: Option<u64>,
    /// Max memory MB.
    #[serde(default)]
    pub max_memory_mb: Option<u64>,
    /// Max file size MB.
    #[serde(default)]
    pub max_file_size_mb: Option<u64>,
    /// OS sandbox policy, or `false` to opt this hook out.
    #[serde(default)]
    pub sandbox: Option<RawSandboxSetting>,
    /// Absolute paths a `FileChanged` hook wants observed: a string or array.
    #[serde(default)]
    pub watch: Option<serde_json::Value>,
}

/// The two shapes the `sandbox` key accepts.
///
/// `false` is the short opt-out; an object is a policy. `true` means the
/// default policy. Anything else — including an unknown key inside the object
/// — is refused at load rather than silently ignored; that entry is skipped
/// and the rest of the source still loads.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum RawSandboxSetting {
    /// `"sandbox": false` (or `true`).
    Toggle(bool),
    /// `"sandbox": { ... }`.
    Config(HookSandboxConfig),
}

impl RawSandboxSetting {
    fn into_config(self) -> HookSandboxConfig {
        match self {
            Self::Toggle(enabled) => HookSandboxConfig {
                enabled,
                ..HookSandboxConfig::default()
            },
            Self::Config(config) => config,
        }
    }
}

/// Read a `watch`/`watchPaths` value as a list of absolute paths.
///
/// Both spellings the hook surface uses are accepted: a single path string or
/// an array of path strings. The field is all-or-nothing — one non-string
/// entry or one relative path rejects every path in it. A relative path is
/// never useful here: the watcher would resolve it against whatever working
/// directory it happened to hold, which is not the one the hook author meant.
#[must_use]
pub fn parse_absolute_paths(value: &serde_json::Value, field: &str) -> Vec<String> {
    let paths: Vec<String> = match value {
        serde_json::Value::String(path) => vec![path.clone()],
        serde_json::Value::Array(entries) => {
            let mut paths = Vec::with_capacity(entries.len());
            for entry in entries {
                let Some(path) = entry.as_str() else {
                    tracing::warn!(
                        field,
                        value = %entry,
                        "hook {field} must contain only path strings; ignoring the whole field"
                    );
                    return Vec::new();
                };
                paths.push(path.to_string());
            }
            paths
        }
        other => {
            tracing::warn!(
                field,
                value = %other,
                "hook {field} must be a path string or an array of path strings; ignoring it"
            );
            return Vec::new();
        }
    };

    if let Some(relative) = paths
        .iter()
        .find(|path| !std::path::Path::new(path).is_absolute())
    {
        tracing::warn!(
            field,
            path = %relative,
            "hook {field} contains a relative path; ignoring the whole field"
        );
        return Vec::new();
    }

    dedupe(paths)
}

/// Deserialize `HookConfig::watch`, which accepts a string or an array.
pub(super) fn deserialize_watch<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let paths = parse_absolute_paths(&value, "watch");
    Ok(if paths.is_empty() { None } else { Some(paths) })
}

/// Remove duplicates while keeping the first occurrence's order.
pub(super) fn dedupe(paths: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

/// The fields every hook kind shares, taken from its raw configuration.
///
/// The kind-specific fields (`command`, `http`, `prompt`/`model`, `mcp`) are
/// filled in by the caller; the tier is assigned by the caller too, from where
/// the settings came from.
pub(super) fn from_raw(raw: &RawHookConfig, timeout_ms: u64) -> HookConfig {
    HookConfig {
        event: raw.event.clone(),
        kind: raw.kind,
        command: String::new(),
        http: None,
        prompt: None,
        model: None,
        mcp: None,
        env: raw.env.clone().unwrap_or_default(),
        cwd: raw.cwd.clone(),
        internal: raw.internal.unwrap_or(false),
        timeout_ms,
        priority: raw.priority.unwrap_or(0),
        dry_run: raw.dry_run.unwrap_or(false),
        stream: raw.stream.unwrap_or(false),
        max_cpu_seconds: raw.max_cpu_seconds,
        max_memory_mb: raw.max_memory_mb,
        max_file_size_mb: raw.max_file_size_mb,
        sandbox: raw.sandbox.clone().map(RawSandboxSetting::into_config),
        watch: raw
            .watch
            .as_ref()
            .map(|value| parse_absolute_paths(value, "watch"))
            .filter(|paths| !paths.is_empty()),
        tier: HookTier::Core,
    }
}

/// Read the behaviour modifiers a raw settings entry carries.
///
/// `if`, `once`, `statusMessage`, and `continueOnBlock` are a separate axis
/// from the hook kind: every kind honours them, `command` and `http` included.
/// The only field that can still be impossible is a non-string `if` — a
/// condition the engine cannot evaluate — which is refused here with a reason
/// rather than silently dropped.
pub(super) fn modifiers_from_raw(raw: &RawHookConfig) -> HookModifiers {
    let condition = match raw.if_condition.as_ref() {
        None => None,
        Some(serde_json::Value::String(condition)) => Some(HookCondition::parse(condition)),
        Some(other) => {
            tracing::warn!(
                event = %raw.event,
                value = %other,
                "hook 'if' must be a string (a tool rule like \"Bash(git*)\" or a glob); \
                 ignoring the condition"
            );
            None
        }
    };
    HookModifiers {
        condition,
        once: raw.once.unwrap_or(false),
        status_message: raw.status_message.clone(),
        continue_on_block: raw.continue_on_block.unwrap_or(false),
    }
}
