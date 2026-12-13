//! Public type definitions for Codape.

use serde::{Deserialize, Serialize};

use crate::ui_protocol::UiElement;

/// Role of a message in the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Role {
    /// System prompt or context.
    System,
    /// User input.
    User,
    /// Assistant response.
    Assistant,
    /// Tool execution result.
    Tool,
}

/// A provider thinking block from an extended-thinking response.
///
/// Providers in thinking mode emit this block before the visible text and
/// tool_use blocks and require it to be sent back unchanged on the next
/// request. `signature` is an opaque provider token and must be round-tripped
/// verbatim.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThinkingBlock {
    /// The reasoning text.
    pub thinking: String,
    /// Opaque provider signature for the block.
    pub signature: String,
}

/// A provider-side tool block, kept exactly as the provider wrote it.
///
/// A server tool call (`server_tool_use`) and its result
/// (`web_search_tool_result`, `bash_code_execution_tool_result`, …) are one
/// unit the provider validates on the way back in: the result carries the
/// sources, the container id or the exit code that the next request is checked
/// against. Re-modelling each shape would mean the round-trip is only as
/// faithful as our struct, and a field we did not know about would be silently
/// dropped. The block is stored verbatim and sent back verbatim.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerBlock {
    /// The provider's own JSON for the block.
    pub block: serde_json::Value,
}

impl ServerBlock {
    /// Wrap a provider block.
    #[must_use]
    pub const fn new(block: serde_json::Value) -> Self {
        Self { block }
    }

    /// The block's `type` field, when it has one.
    #[must_use]
    pub fn block_type(&self) -> Option<&str> {
        self.block.get("type").and_then(serde_json::Value::as_str)
    }

    /// A one-line label for a UI that has to show the block happened.
    ///
    /// Server tool work is invisible by nature — the user sees the answer it
    /// produced and none of the calls — so this is what lets a transcript say
    /// a search ran rather than leave a silent gap.
    #[must_use]
    pub fn summary(&self) -> String {
        match self.block_type().unwrap_or("server block") {
            "server_tool_use" => {
                let name = self
                    .block
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("a provider tool");
                format!("provider ran {name}")
            }
            other => other.replace('_', " "),
        }
    }
}

/// Content of a message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum MessageContent {
    /// Plain text content.
    Text(String),
    /// A tool call request.
    ToolCall(ToolCall),
    /// A tool execution result.
    ToolResult(ToolResult),
    /// A provider thinking block that must be round-tripped.
    Thinking(ThinkingBlock),
    /// An image the person attached to their turn (`--image`, a pasted
    /// screenshot, or an image `@path`).
    ///
    /// It rides in its own message so nothing that reads text has to know
    /// about it, and the request builder merges it into the preceding user
    /// message as an image block. A provider that cannot take images is
    /// handled where the request is built, not here.
    Image(ImageBlock),
    /// A block produced by a tool the provider ran itself.
    ///
    /// The engine never executes these: [`ToolCall`] blocks come back for
    /// local dispatch, and these are the provider's own work — a search it
    /// performed, code it ran in its sandbox. They belong to the assistant
    /// turn that produced them and go back to the provider unchanged.
    ServerBlock(ServerBlock),
}

/// A single message in a conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// The role of the message sender.
    pub role: Role,
    /// The content of the message.
    pub content: MessageContent,
}

impl Message {
    /// Create a new system message.
    #[must_use]
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: MessageContent::Text(text.into()),
        }
    }

    /// Create a new user message.
    #[must_use]
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: MessageContent::Text(text.into()),
        }
    }

    /// Create a new assistant message.
    #[must_use]
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Text(text.into()),
        }
    }

    /// Create a new tool result message.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)]
    pub fn tool(result: ToolResult) -> Self {
        Self {
            role: Role::Tool,
            content: MessageContent::ToolResult(result),
        }
    }
}

/// A request to invoke a tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// Unique identifier for this tool call.
    pub id: String,
    /// Name of the tool to invoke.
    pub name: String,
    /// JSON-encoded input arguments.
    pub input: serde_json::Value,
}

impl ToolCall {
    /// Build a short, safe activity summary for interactive UI surfaces.
    #[must_use]
    pub fn activity_summary(&self) -> String {
        Self::summarize_activity(&self.name, &self.input)
    }

    /// What kind of work this call is, for a surface that reports a phase.
    ///
    /// The status line used to print the call's summary verbatim, so a person
    /// watched one row of prose — `Running cargo test -p codape-cli...` —
    /// instead of knowing whether the agent was reading, editing, or running
    /// the suite. Those are the three states a long turn is actually in, and
    /// they are properties of the tool, not of the sentence describing it:
    /// parsing the summary back into a phase would break the moment a filename
    /// contained "test".
    ///
    /// Deliberately coarse. Everything that is not a known tool is
    /// [`ToolPhase::Other`], because a phase model that guesses is worse than
    /// one that admits it does not know. See [`ToolPhase::of`].
    #[must_use]
    pub fn phase(&self) -> ToolPhase {
        ToolPhase::of(&self.name, Some(&self.input))
    }

    /// Build a short, safe activity summary for a tool name and input payload.
    #[must_use]
    pub fn summarize_activity(name: &str, input: &serde_json::Value) -> String {
        match name.to_ascii_lowercase().as_str() {
            "read" => extract_tool_string(input, &["file_path", "path", "file"]).map_or_else(
                || "Reading files...".into(),
                |path| format!("Reading {}...", summarize_tool_text(path)),
            ),
            "grep" | "rg" => extract_tool_string(input, &["pattern"]).map_or_else(
                || "Searching code...".into(),
                |pattern| format!("Searching for {}...", summarize_tool_text(pattern)),
            ),
            "glob" => extract_tool_string(input, &["pattern"]).map_or_else(
                || "Discovering files...".into(),
                |pattern| format!("Finding files matching {}...", summarize_tool_text(pattern)),
            ),
            "currentdir" | "current_dir" => "Checking current directory...".into(),
            "listdir" | "list_dir" => extract_tool_string(input, &["path"]).map_or_else(
                || "Listing files in current directory...".into(),
                |path| format!("Listing files in {}...", summarize_tool_text(path)),
            ),
            "bash" | "shell" => extract_tool_string(input, &["command", "cmd"]).map_or_else(
                || "Running shell command...".into(),
                |command| format!("Running {}...", summarize_tool_text(command)),
            ),
            "write" => extract_tool_string(input, &["file_path", "path", "file"]).map_or_else(
                || "Writing file...".into(),
                |path| format!("Writing {}...", summarize_tool_text(path)),
            ),
            "edit" => extract_tool_string(input, &["file_path", "path", "file"]).map_or_else(
                || "Applying changes...".into(),
                |path| format!("Updating {}...", summarize_tool_text(path)),
            ),
            "apply_patch" => "Applying changes...".into(),
            "task" => "Delegating task...".into(),
            "web_fetch" => extract_tool_string(input, &["url"]).map_or_else(
                || "Fetching from the web...".into(),
                |url| format!("Fetching {}...", summarize_tool_text(url)),
            ),
            "web_search" => extract_tool_string(input, &["query"]).map_or_else(
                || "Searching the web...".into(),
                |query| format!("Searching the web for {}...", summarize_tool_text(query)),
            ),
            _ => format!("Running {name}..."),
        }
    }
}

fn extract_tool_string<'a>(input: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| input.get(*key).and_then(serde_json::Value::as_str))
}

/// What the model is doing, as a surface can report it.
///
/// A property of a tool call rather than of the sentence describing it — see
/// [`ToolCall::phase`]. The variants are the states a long turn is legibly in;
/// they are not a task taxonomy and nothing should grow one here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolPhase {
    /// Reading files: the agent is looking, not changing anything.
    Reading,
    /// Searching: grep, glob, or the web.
    Searching,
    /// Changing files.
    Editing,
    /// A shell command, split further by the program it runs.
    Shell,
    /// Running a built-in or project test suite.
    Testing,
    /// Building or type-checking.
    Building,
    /// A version-control command.
    Git,
    /// A package manager.
    Installing,
    /// A sub-agent.
    Delegating,
    /// Anything else, named or not.
    Other,
}

impl ToolPhase {
    /// Classify a tool by its name and, for a shell, its command.
    ///
    /// Takes the name and input rather than a [`ToolCall`] because the event
    /// that drives the status line carries exactly those two things
    /// (`EngineEvent::ToolCallStart`), and a surface should not have to
    /// reconstruct a call to ask what phase it is in.
    #[must_use]
    pub fn of(name: &str, input: Option<&serde_json::Value>) -> Self {
        match name.to_ascii_lowercase().as_str() {
            "read" | "listdir" | "list_dir" | "currentdir" | "current_dir" => Self::Reading,
            "grep" | "rg" | "glob" | "web_search" | "web_fetch" => Self::Searching,
            "write" | "edit" | "apply_patch" | "notebook_edit" => Self::Editing,
            "bash" | "shell" | "powershell" => input.map_or(Self::Shell, shell_phase),
            "task" | "agent" => Self::Delegating,
            _ => Self::Other,
        }
    }

    /// The label a status line shows for this phase.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Reading => "Reading",
            Self::Searching => "Searching",
            Self::Editing => "Editing",
            Self::Shell => "Running a command",
            Self::Testing => "Running tests",
            Self::Building => "Building",
            Self::Git => "Using git",
            Self::Installing => "Installing packages",
            Self::Delegating => "Delegating to an agent",
            Self::Other => "Working",
        }
    }
}

/// Split a shell command into the phase its first word implies.
///
/// Only the first word is read, and only the first *meaningful* one: `cargo
/// test` and `cargo build` are different phases while `sudo cargo test` is the
/// same as `cargo test`. Suggestions, so an unrecognised command is
/// [`ToolPhase::Shell`] rather than a guess.
fn shell_phase(input: &serde_json::Value) -> ToolPhase {
    let Some(command) = extract_tool_string(input, &["command", "cmd"]) else {
        return ToolPhase::Shell;
    };
    let mut words = command.split_whitespace().filter(|word| {
        !matches!(
            *word,
            "sudo" | "env" | "time" | "nohup" | "command" | "exec"
        )
    });
    // Command prefixes in `VAR=value` form say nothing about the program.
    let program = words.find(|word| !word.contains('=')).unwrap_or("");
    let argument = words.next().unwrap_or("");
    match program {
        "cargo" => match argument {
            "test" | "nextest" | "bench" => ToolPhase::Testing,
            "build" | "check" | "clippy" | "doc" => ToolPhase::Building,
            "install" => ToolPhase::Installing,
            _ => ToolPhase::Shell,
        },
        "npm" | "pnpm" | "yarn" | "bun" => match argument {
            "test" | "t" => ToolPhase::Testing,
            "install" | "i" | "add" => ToolPhase::Installing,
            "build" => ToolPhase::Building,
            _ => ToolPhase::Shell,
        },
        "pytest" | "jest" | "vitest" | "mocha" | "rspec" | "ctest" => ToolPhase::Testing,
        "make" => match argument {
            "test" | "check" => ToolPhase::Testing,
            _ => ToolPhase::Building,
        },
        "go" => match argument {
            "test" => ToolPhase::Testing,
            "build" | "vet" => ToolPhase::Building,
            _ => ToolPhase::Shell,
        },
        "python" | "python3" | "node" | "deno" => {
            if command.contains("test") {
                ToolPhase::Testing
            } else {
                ToolPhase::Shell
            }
        }
        "git" => ToolPhase::Git,
        "pip" | "pip3" | "uv" | "poetry" | "apt" | "apt-get" | "brew" | "pacman" | "dnf" => {
            ToolPhase::Installing
        }
        _ => ToolPhase::Shell,
    }
}

/// The status line for a tool that is running: `Running tests · cargo test`.
///
/// The phase comes first because it is the state a person is waiting on, then
/// the subject, which the call's input knows and the summary only implies. The
/// transcript row still prints the whole summary; this is the footer.
///
/// `summary` is what a phase of [`ToolPhase::Other`] falls back to, and what a
/// call whose input names nothing falls back to — an MCP tool with no path or
/// command still has its own name in the summary.
#[must_use]
pub fn running_status(name: &str, input: Option<&serde_json::Value>, summary: &str) -> String {
    let phase = ToolPhase::of(name, input);
    if phase == ToolPhase::Other {
        return summary.to_string();
    }
    let subject = tool_subject(name, input).unwrap_or_else(|| summary.to_string());
    format!("{} · {subject}", phase.label())
}

/// The path, pattern, command, URL or query a tool is working on.
fn tool_subject(name: &str, input: Option<&serde_json::Value>) -> Option<String> {
    let input = input?;
    let raw = match name.to_ascii_lowercase().as_str() {
        "read" | "write" | "edit" | "notebook_edit" => {
            extract_tool_string(input, &["file_path", "path", "file"])
        }
        "grep" | "rg" | "glob" | "web_search" => extract_tool_string(input, &["pattern", "query"]),
        "bash" | "shell" | "powershell" => extract_tool_string(input, &["command", "cmd"]),
        "web_fetch" => extract_tool_string(input, &["url"]),
        _ => None,
    }?;
    Some(summarize_tool_text(raw))
}

fn summarize_tool_text(text: &str) -> String {
    const MAX_CHARS: usize = 60;

    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_CHARS {
        collapsed
    } else {
        let clipped: String = collapsed.chars().take(MAX_CHARS - 3).collect();
        format!("{clipped}...")
    }
}

/// Minimum token cost of one attached image, for context accounting.
///
/// Providers bill an image by its pixel tiles, not by the length of its base64
/// payload, and a screen-sized capture lands near 1.5k tokens — so this floor
/// keeps a small screenshot from looking free. It is a floor, not the whole
/// estimate: the wire carries the base64 bytes, gateways cap requests in
/// bytes, and the compactor charges the larger of the two measures (see
/// `message_token_estimate` in `compact.rs`).
pub const IMAGE_TOKEN_ESTIMATE: usize = 1_500;

/// An inline image attached to a message.
///
/// `data` is base64-encoded image bytes without a data-URI prefix, matching
/// the shape providers expect for base64 image sources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ImageBlock {
    /// MIME type of the image, e.g. `image/png`.
    pub media_type: String,
    /// Base64-encoded image bytes, without a data-URI prefix.
    pub data: String,
}

/// The result of a tool execution.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolResult {
    /// The tool call this result corresponds to.
    pub tool_call_id: String,
    /// Output from the tool.
    pub output: String,
    /// Whether the tool execution failed.
    pub is_error: bool,
    /// Images returned by the tool, forwarded to the model as image blocks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageBlock>,
}

impl ToolResult {
    /// Build a text-only tool result.
    #[must_use]
    pub fn text(tool_call_id: impl Into<String>, output: impl Into<String>) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            output: output.into(),
            is_error: false,
            images: Vec::new(),
        }
    }
}

/// Token usage summary for an API response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSummary {
    /// Number of input tokens.
    pub input_tokens: usize,
    /// Number of output tokens.
    pub output_tokens: usize,
    /// Number of tokens served from cache.
    pub cache_read_tokens: usize,
    /// Number of tokens written to cache.
    pub cache_creation_tokens: usize,
}

impl UsageSummary {
    /// The input size the provider actually billed for this request.
    ///
    /// Providers differ in what `input_tokens` counts. Anthropic's API reports
    /// only the tokens that were *not* served from cache, with
    /// `cache_read_input_tokens` and `cache_creation_input_tokens` alongside;
    /// the request as a whole is the sum. OpenAI-compatible endpoints report
    /// the full `prompt_tokens` in `input_tokens` and leave the cache fields
    /// at zero, so the sum is the same number there.
    ///
    /// This is the only measurement of the request that does not come from
    /// the `chars / 4` heuristic, which is why compaction anchors on it.
    #[must_use]
    pub const fn prompt_tokens(&self) -> usize {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_creation_tokens)
    }

    /// Add two usage reports, saturating at `usize::MAX`.
    ///
    /// Accumulating a session used to mean looping over the turn history and
    /// adding four fields at each step; a `+` there panics on overflow in debug
    /// and wraps in release, and a session that large is exactly the one where
    /// a wrong total matters.
    #[must_use]
    pub const fn saturating_add(&self, other: &Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            cache_read_tokens: self
                .cache_read_tokens
                .saturating_add(other.cache_read_tokens),
            cache_creation_tokens: self
                .cache_creation_tokens
                .saturating_add(other.cache_creation_tokens),
        }
    }
}

/// How a model wants extended thinking expressed on the wire.
///
/// The Messages API changed this encoding, and the two forms are mutually
/// exclusive: a model rejects the other one with a 400 rather than ignoring
/// it. See [`ModelId::thinking_encoding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingEncoding {
    /// `{"type":"adaptive"}`, with depth steered by `output_config.effort`.
    /// Claude 4.7 and later.
    Adaptive,
    /// `{"type":"enabled","budget_tokens":N}`. Claude 4.6 (deprecated) and
    /// everything older.
    BudgetTokens,
}

/// Identifier for an Anthropic model.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelId(pub String);

impl ModelId {
    /// Claude Opus 5.5
    #[must_use]
    pub fn opus() -> Self {
        Self("claude-opus-5-5".into())
    }

    /// Claude Sonnet 5.5
    #[must_use]
    pub fn sonnet() -> Self {
        Self("claude-sonnet-5-5".into())
    }

    /// Claude Haiku 5.5
    #[must_use]
    pub fn haiku() -> Self {
        Self("claude-haiku-5-5".into())
    }

    /// Resolve the names a person types for a model.
    ///
    /// `/model`, `-m`, a settings `model`, and an MCP server's model hint all
    /// name a model the same way, and each used to carry its own match arm.
    /// They drifted: the interactive path resolved `opus` while the headless
    /// one forwarded the literal string, which the provider rejects. This is
    /// the one table they all read.
    ///
    /// A bare family name (`opus`) follows the release the binary was built
    /// against; `opus-4` and friends pin the family without pinning the
    /// version, so a new release does not need a CLI change. Anything else is
    /// taken as a model id verbatim, which is what lets a provider-specific
    /// name through.
    #[must_use]
    pub fn from_alias(name: &str) -> Self {
        let trimmed = name.trim();
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "opus" => Self::opus(),
            "sonnet" => Self::sonnet(),
            "haiku" => Self::haiku(),
            "opus-4" => Self("claude-opus-4-6".into()),
            "sonnet-4" => Self("claude-sonnet-4-6".into()),
            "haiku-4" => Self("claude-haiku-4-5-20251001".into()),
            _ => Self(trimmed.to_string()),
        }
    }

    /// How this model wants extended thinking expressed on the wire.
    ///
    /// The API changed the encoding twice, and the two are not
    /// interchangeable: sending the wrong one is a 400, not a degradation.
    ///
    /// - **4.7 and later** accept only `{"type":"adaptive"}`, and depth is
    ///   steered with a top-level `output_config.effort` rather than a token
    ///   budget. `{"type":"enabled","budget_tokens":N}` is rejected.
    /// - **4.6** accepts both, but `budget_tokens` is deprecated. Adaptive is
    ///   the forward-compatible choice.
    /// - **4.5 and earlier** accept only `{"type":"enabled","budget_tokens":N}`;
    ///   `{"type":"adaptive"}` is rejected.
    ///
    /// Unknown model names use the legacy encoding, because a gateway model
    /// that predates adaptive thinking is the likelier case, and because an
    /// unknown model is already reported as an unknown context window.
    #[must_use]
    pub fn thinking_encoding(&self) -> ThinkingEncoding {
        let name = normalized_model_name(&self.0);

        // 5.x and any 4.x at 4.6 or above are adaptive.
        let adaptive = [
            "claude-fable",
            "claude-mythos",
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-haiku-5",
        ]
        .iter()
        .any(|prefix| family_matches(&name, prefix))
            || [
                "claude-opus-4-7",
                "claude-opus-4-8",
                "claude-opus-4-6",
                "claude-sonnet-4-6",
            ]
            .iter()
            .any(|prefix| family_matches(&name, prefix));

        if adaptive {
            ThinkingEncoding::Adaptive
        } else {
            ThinkingEncoding::BudgetTokens
        }
    }

    /// Return the model's context window size in tokens.
    ///
    /// This keeps the original API shape but now consults the full override
    /// chain: environment, the client-data file, the built-in model table, and
    /// finally the conservative unknown floor. Settings and experiment
    /// overrides are supplied by the config crate through
    /// [`ModelId::context_window_with`] and [`ContextWindowResolver`].
    ///
    /// Compaction thresholds are derived from this value, so over-reporting it
    /// means context overflows before anything compacts. Known families are
    /// matched by prefix so dated variants (`claude-sonnet-4-6-20260101`) and
    /// provider-prefixed aliases (`anthropic/claude-sonnet-4-6`) resolve
    /// correctly; anything unrecognised gets a deliberately conservative floor
    /// rather than the largest window we happen to know, so the failure mode is
    /// early compaction rather than a hard context-length error.
    #[must_use]
    pub fn context_window(&self) -> usize {
        Self::context_window_for(&self.0)
    }

    /// Context window for this model, resolved through an explicit override
    /// chain.
    #[must_use]
    pub fn context_window_with(&self, resolver: &ContextWindowResolver) -> usize {
        resolver.resolve(&self.0)
    }

    /// Context window for a raw model name, using the process environment,
    /// client-data file, and built-in table.
    #[must_use]
    pub fn context_window_for(name: &str) -> usize {
        ContextWindowResolver::from_env_and_client_data().resolve(name)
    }

    /// Context window from the built-in model table only, ignoring overrides.
    ///
    /// Useful for diagnostics and for callers that need a pure,
    /// environment-independent answer.
    #[must_use]
    pub fn table_context_window_for(name: &str) -> usize {
        table_context_window(name).unwrap_or(UNKNOWN_CONTEXT_WINDOW)
    }
}

mod model;
use model::table_context_window;
pub use model::{
    CLAUDE_CONTEXT_WINDOW, CLAUDE_LONG_CONTEXT_WINDOW, CONTEXT_WINDOW_CLIENT_DATA_FILE,
    CONTEXT_WINDOW_ENV, CONTEXT_WINDOW_MODEL_ENV_PREFIX, ContextWindowOverrides,
    ContextWindowResolver, ContextWindowSource, LearnedTokenRatio, MAX_TOKEN_RATIO_MULTIPLIER,
    MIN_RATIO_SAMPLE_HEURISTIC, MIN_RATIO_SAMPLE_PROVIDER, MIN_TOKEN_RATIO_DIVISOR,
    MODEL_CONTEXT_WINDOWS, MODEL_MAX_OUTPUT_TOKENS, ResolvedContextWindow,
    TOKEN_RATIO_CLIENT_DATA_FILE, TOKEN_RATIO_DECAY_TOKENS, TokenRatioStore,
    UNKNOWN_CONTEXT_WINDOW, config_home_dir, context_window_client_data_path, family_matches,
    normalized_model_name, sanitized_model_env_name, table_max_output_tokens,
    token_ratio_client_data_path,
};

/// Lifecycle events for a sub-agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentLifecycleEvent {
    /// Agent started execution.
    Started,
    /// Agent completed its task.
    Completed {
        /// Summary of work done.
        summary: String,
    },
    /// Agent failed.
    Failed {
        /// Error message.
        error: String,
    },
    /// Agent is idle.
    Idle {
        /// Reason for idleness.
        reason: String,
    },
    /// Agent executed a tool call.
    ToolCall {
        /// Tool name.
        name: String,
        /// Tool arguments.
        args: serde_json::Value,
    },
    /// Agent produced a text delta.
    TextDelta(String),
}

/// Events emitted by the engine to the UI/SDK.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum EngineEvent {
    /// A text delta from the assistant.
    TextDelta(String),
    /// A thinking delta from the assistant.
    ///
    /// The transcript shows it as a folded row, distinct from the answer:
    /// thinking is what the model said to itself, and mixing it into
    /// [`TextDelta`](Self::TextDelta) would put it in the middle of the
    /// response and in every copy of it. A provider that does not stream
    /// thinking simply never emits this.
    ThinkingDelta(String),
    /// A tool call has started executing.
    ToolCallStart {
        /// Unique call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// Safe activity summary for interactive UI surfaces.
        summary: String,
        /// The call's own input, when the producer had it.
        ///
        /// The summary is a rendering, not the request: a transcript built
        /// from summaries cannot say which command ran or which file was
        /// edited, which is exactly what a benchmark review needs. Carried
        /// here so a protocol writer can expose it on request
        /// (`--verbose-tool-input`); UI surfaces keep using `summary`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<serde_json::Value>,
    },
    /// A tool call has completed.
    ToolCallEnd {
        /// Unique call identifier.
        id: String,
        /// Execution result.
        result: ToolResult,
    },
    /// A one-line, model-written description of a tool use.
    ///
    /// Emitted only when the `tool_use_summaries` flag is on, before the
    /// matching [`ToolCallStart`](Self::ToolCallStart). The UI can use it as
    /// the display label; the engine falls back to
    /// [`ToolCall::activity_summary`](crate::types::ToolCall::activity_summary)
    /// when summarization is unavailable, so this event is advisory.
    ToolUseSummary {
        /// The tool call this summary describes.
        id: String,
        /// Tool name.
        name: String,
        /// One-line summary, already trimmed to a single line.
        summary: String,
    },
    /// One provider message completed: what it billed and how it ended.
    ///
    /// The per-message ledger the aggregate `result` frame cannot give: which
    /// turn spent 300 K thinking tokens, and whether the model *chose* to
    /// stop or the ceiling *cut* it (`stop_reason`). Without it, a budget
    /// question about a stream consumer's run can only be answered from the
    /// cost tracker after the fact — or, as the Terminal-Bench campaign
    /// actually did, from the pair arm's accidental session files.
    ///
    /// Emitted after the message's deltas (it describes the finished message)
    /// and before any tool events its calls produce, so a transcript writer
    /// can attach it to the turn it belongs to.
    MessageStats {
        /// What this one message billed.
        usage: UsageSummary,
        /// The provider's raw stop reason for this message.
        stop_reason: String,
    },
    /// A compact boundary marker was inserted.
    CompactBoundary,
    /// The session history was replaced in place (compaction, rewind), with
    /// the full new history.
    ///
    /// The transcript file has exactly one writer — the session owner's sink,
    /// which appends by count between events. The engine used to rewrite the
    /// file itself here, and the sink then appended its stale tail after the
    /// rewritten prefix: messages between the sink's count and the compacted
    /// length were lost from disk, and the `tool_use`/`tool_result` pairs they
    /// held broke every later resume. The owner persists this list through
    /// its own writer; a caller that does not persist transcripts simply
    /// drops the event.
    HistoryRewritten {
        /// The complete replacement history.
        messages: Vec<Message>,
    },
    /// Compaction was requested, ran, or stood down, and why.
    ///
    /// [`CompactBoundary`](Self::CompactBoundary) says a marker was written;
    /// this says *why* compaction happened or did not, which a caller cannot
    /// read off a boundary and a test cannot read off a log line.
    Compaction(CompactionEvent),
    /// A permission request needs user input.
    PermissionRequest {
        /// Unique request identifier.
        id: String,
        /// Tool name.
        tool: String,
        /// Tool arguments.
        args: serde_json::Value,
    },
    /// An elicitation request needs user input.
    ElicitationRequest {
        /// Unique request identifier.
        id: String,
        /// Prompt message.
        message: String,
    },
    /// An elevation request needs user input (elevated privileges required).
    ElevationRequest {
        /// Unique request identifier.
        id: String,
        /// Tool name requiring elevation.
        tool: String,
        /// Reason for elevation.
        reason: String,
    },
    /// The session has ended.
    SessionEnd,
    /// An event from a sub-agent.
    AgentEvent {
        /// Agent identifier.
        agent_id: String,
        /// The lifecycle event.
        event: AgentLifecycleEvent,
    },
    /// A notification message (e.g., API degradation warning).
    Notification {
        /// Notification message.
        message: String,
    },
    /// A mod contributed a UI element tree during a hook call.
    ///
    /// Emitted only when the hook's aggregate result carried at least one
    /// element. The tree is a host-owned snapshot ([`UiElement`]); the host
    /// renders it without consulting the mod's runtime, so a slow or unloaded
    /// mod cannot break rendering.
    ModUi(Vec<UiElement>),
    /// A mod asked the host to change one of its persistent panels.
    ///
    /// Distinct from [`ModUi`](Self::ModUi), which appends a block to the
    /// transcript and is forgotten. A panel stays on screen until it is
    /// replaced or cleared, so these arrive as changes to a slot the surface
    /// owns rather than as content. Emitted only when the hook's aggregate
    /// result carried at least one change; a headless run has no panels and
    /// ignores them.
    ModPanel(Vec<crate::ui_protocol::ModPanelUpdate>),
    /// A permission explanation was generated for a tool request.
    PermissionExplanation {
        /// Tool name.
        tool: String,
        /// Generated explanation text.
        explanation: String,
    },
    /// The streaming response was interrupted mid-turn.
    StreamInterrupted {
        /// "error" (failed; partial content may be missing) or the provider
        /// stop reason such as "max_tokens" (legitimate truncation).
        reason: String,
        /// Length of partial text already delivered to the UI.
        partial_len: usize,
        /// Whether the engine will automatically re-request.
        will_retry: bool,
    },
}

/// A compaction lifecycle event, carried by [`EngineEvent::Compaction`].
///
/// This is the wire-shaped mirror of the engine's `CompactOutcome`, plus the
/// timer's *request*: the strategies and triggers are named as strings so the
/// frame survives a round trip through the wire protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CompactionEvent {
    /// The idle cache-TTL timer asked the session to compact.
    ///
    /// This is a request, not an outcome: the timer cannot compact an idle
    /// session by itself, so it says why compaction would be worth running.
    Requested {
        /// What asked for it (`cache_ttl`).
        trigger: String,
    },
    /// Compaction ran and removed tokens.
    Compacted {
        /// The rung that was requested.
        strategy: String,
        /// What actually ran.
        effective: String,
        /// What triggered it.
        trigger: String,
        /// Estimated tokens removed.
        tokens_removed: usize,
        /// Messages left after compaction.
        messages_remaining: usize,
        /// Whole-request size before the pass.
        tokens_before: usize,
        /// Whole-request size after the pass.
        tokens_after: usize,
        /// The landing line the pass was judged against.
        target_tokens: usize,
        /// The non-compactable prefix included in both sizes.
        prefix_tokens: usize,
        /// What became of the summary step: `summarized`, `not_requested`,
        /// `range_too_small`, `empty` or `failed`.
        ///
        /// A pass that summarized and one that fell back to the rules leave
        /// very different amounts of history; a transcript without this field
        /// cannot tell them apart. Old frames omit it, hence the default.
        #[serde(default)]
        summary: String,
        /// Provider-anchored whole-request size before the pass, when an
        /// answered request anchors one. The sizes either side are estimates;
        /// this is the number the trigger was judged against, and the gap
        /// between the two rulers is what makes a target overshoot legible.
        #[serde(default)]
        measured_tokens: Option<usize>,
        /// The fixed overhead the targets subtracted, in strategy units.
        #[serde(default)]
        fixed_tokens: usize,
    },
    /// The check ran but this trigger stood down: the other path owns it.
    DeferredToThresholdPath {
        /// Estimated tokens at the time.
        estimated_tokens: usize,
    },
    /// The recovery retry budget is spent.
    SkippedRecoveryBudget {
        /// Recovery attempts already made.
        recovery_count: u32,
        /// The limit.
        max: u32,
    },
    /// Auto-compaction is paused after consecutive failures.
    CircuitBreakerOpen {
        /// Consecutive failures so far.
        consecutive_failures: u32,
        /// The limit.
        max: u32,
    },
    /// The Stop hook ended the turn instead of compacting.
    StopHookTerminated {
        /// The hook's reason.
        reason: String,
    },
    /// A recent pass removed nothing, and the context has not changed enough
    /// for another one to come out differently.
    BackedOff {
        /// Consecutive passes that removed nothing so far.
        consecutive_no_progress: u32,
        /// Measured size of the request now.
        estimated_tokens: usize,
        /// Measured size at which the last no-progress pass ran.
        last_tokens: usize,
        /// Measured size at which a pass is worth another attempt.
        retry_at: usize,
    },
    /// No pass can put the request under the landing line: the provider
    /// measured a request whose fixed part already fills it.
    ///
    /// The context is still usable — nothing is lost — but compacting it
    /// again cannot buy headroom, so the engine stops trying until the
    /// situation changes.
    Uncompactable {
        /// The request's non-history overhead (strategy units).
        fixed_tokens: usize,
        /// The landing line the overhead already fills (strategy units).
        landing_tokens: usize,
        /// The smallest whole request a pass keeping a quarter of the history
        /// could leave (strategy units).
        minimum_tokens: usize,
    },
    /// Compaction ran but removed nothing.
    NoProgress {
        /// The rung that was requested.
        strategy: String,
        /// What actually ran.
        effective: String,
        /// What triggered it.
        trigger: String,
        /// Tokens before.
        tokens_before: usize,
        /// Tokens after.
        tokens_after: usize,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, input: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "1".into(),
            name: name.into(),
            input,
        }
    }

    #[test]
    fn a_tool_call_knows_which_phase_it_is() {
        let json = serde_json::json!({});
        assert_eq!(call("Read", json.clone()).phase(), ToolPhase::Reading);
        assert_eq!(call("Grep", json.clone()).phase(), ToolPhase::Searching);
        assert_eq!(call("Edit", json.clone()).phase(), ToolPhase::Editing);
        assert_eq!(call("Task", json.clone()).phase(), ToolPhase::Delegating);
        assert_eq!(call("mcp__foo__bar", json).phase(), ToolPhase::Other);
    }

    #[test]
    fn a_shell_command_is_classified_by_its_program_and_first_argument() {
        let phase = |command: &str| call("Bash", serde_json::json!({ "command": command })).phase();
        assert_eq!(phase("cargo test -p codape-cli"), ToolPhase::Testing);
        assert_eq!(phase("cargo nextest run"), ToolPhase::Testing);
        assert_eq!(phase("cargo clippy --workspace"), ToolPhase::Building);
        assert_eq!(phase("cargo build --release"), ToolPhase::Building);
        assert_eq!(
            phase("cargo install just"),
            ToolPhase::Installing,
            "install is not building"
        );
        assert_eq!(phase("git status"), ToolPhase::Git);
        assert_eq!(phase("npm test"), ToolPhase::Testing);
        assert_eq!(phase("npm install"), ToolPhase::Installing);
        assert_eq!(phase("pytest -q"), ToolPhase::Testing);
        assert_eq!(phase("make"), ToolPhase::Building);
        assert_eq!(phase("go test ./..."), ToolPhase::Testing);
        assert_eq!(phase("pip install requests"), ToolPhase::Installing);
        assert_eq!(phase("ls -la"), ToolPhase::Shell, "nothing known: admit it");
    }

    #[test]
    fn a_wrapper_does_not_hide_the_program() {
        let phase = |command: &str| call("Bash", serde_json::json!({ "command": command })).phase();
        assert_eq!(phase("sudo cargo test"), ToolPhase::Testing);
        assert_eq!(phase("RUST_LOG=debug cargo test"), ToolPhase::Testing);
        assert_eq!(phase("time cargo build"), ToolPhase::Building);
    }

    /// The footer names the state first and the subject second, because the
    /// state is what a person is waiting on and the subject is only useful
    /// once they know what kind of thing is happening.
    #[test]
    fn the_running_label_names_the_phase_then_the_subject() {
        assert_eq!(
            running_status(
                "Bash",
                Some(&serde_json::json!({"command": "cargo test -p codape-cli"})),
                "Running cargo test -p codape-cli...",
            ),
            "Running tests · cargo test -p codape-cli"
        );
        assert_eq!(
            running_status(
                "Read",
                Some(&serde_json::json!({"file_path": "src/lib.rs"})),
                "Reading src/lib.rs...",
            ),
            "Reading · src/lib.rs"
        );
        assert_eq!(
            running_status(
                "Edit",
                Some(&serde_json::json!({"file_path": "src/repl.rs"})),
                "Updating src/repl.rs...",
            ),
            "Editing · src/repl.rs"
        );
    }

    /// A tool the model does not classify keeps its own summary: the phase
    /// model is coarse on purpose and must not swallow the one label that
    /// still says what is happening.
    #[test]
    fn an_unknown_tool_keeps_its_summary_verbatim() {
        assert_eq!(
            running_status(
                "mcp__jira__search",
                Some(&serde_json::json!({})),
                "Running mcp__jira__search..."
            ),
            "Running mcp__jira__search..."
        );
        // Known tool, but the input names nothing: same fallback.
        assert_eq!(
            running_status(
                "Bash",
                Some(&serde_json::json!({})),
                "Running shell command..."
            ),
            "Running a command · Running shell command..."
        );
        // No input at all (a start event that did not carry one).
        assert_eq!(
            running_status("Read", None, "Reading files..."),
            "Reading · Reading files..."
        );
    }

    #[test]
    fn every_phase_has_a_distinct_label() {
        let phases = [
            ToolPhase::Reading,
            ToolPhase::Searching,
            ToolPhase::Editing,
            ToolPhase::Shell,
            ToolPhase::Testing,
            ToolPhase::Building,
            ToolPhase::Git,
            ToolPhase::Installing,
            ToolPhase::Delegating,
            ToolPhase::Other,
        ];
        let mut labels: Vec<&str> = phases.iter().map(|phase| phase.label()).collect();
        let total = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), total, "two phases read the same");
    }

    // ─── serde roundtrip tests (Phase 0.2 requirement) ──────────────────────

    #[test]
    fn role_roundtrip() {
        for role in [Role::System, Role::User, Role::Assistant, Role::Tool] {
            let json = serde_json::to_string(&role).unwrap();
            let decoded: Role = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, role);
        }
    }

    #[test]
    fn message_text_roundtrip() {
        let msg = Message::user("hello world");
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.role, Role::User);
        assert!(matches!(decoded.content, MessageContent::Text(s) if s == "hello world"));
    }

    #[test]
    fn message_tool_result_roundtrip() {
        let result = ToolResult {
            tool_call_id: "tc_1".into(),
            output: "file content".into(),
            is_error: false,
            images: Vec::new(),
        };
        let msg = Message::tool(result);
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.role, Role::Tool);
        if let MessageContent::ToolResult(r) = &decoded.content {
            assert_eq!(r.tool_call_id, "tc_1");
            assert_eq!(r.output, "file content");
            assert!(!r.is_error);
        } else {
            panic!("expected ToolResult content");
        }
    }

    #[test]
    fn tool_call_roundtrip() {
        let tc = ToolCall {
            id: "tc_abc".into(),
            name: "Read".into(),
            input: serde_json::json!({"path": "Cargo.toml"}),
        };
        let json = serde_json::to_string(&tc).unwrap();
        let decoded: ToolCall = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.id, "tc_abc");
        assert_eq!(decoded.name, "Read");
        assert_eq!(decoded.input["path"], "Cargo.toml");
    }

    #[test]
    fn tool_result_roundtrip() {
        let tr = ToolResult {
            tool_call_id: "tc_xyz".into(),
            output: "success".into(),
            is_error: true,
            images: Vec::new(),
        };
        let json = serde_json::to_string(&tr).unwrap();
        let decoded: ToolResult = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.tool_call_id, "tc_xyz");
        assert_eq!(decoded.output, "success");
        assert!(decoded.is_error);
    }

    #[test]
    fn usage_summary_roundtrip() {
        let usage = UsageSummary {
            input_tokens: 1000,
            output_tokens: 500,
            cache_read_tokens: 200,
            cache_creation_tokens: 100,
        };
        let json = serde_json::to_string(&usage).unwrap();
        let decoded: UsageSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, usage);
    }

    #[test]
    fn prompt_tokens_counts_cached_input_too() {
        // Anthropic reports the uncached remainder in `input_tokens` and the
        // cached parts alongside; the request was all three.
        let anthropic = UsageSummary {
            input_tokens: 400,
            output_tokens: 90,
            cache_read_tokens: 5_000,
            cache_creation_tokens: 600,
        };
        assert_eq!(anthropic.prompt_tokens(), 6_000);

        // An OpenAI-compatible endpoint packs everything into `input_tokens`
        // and leaves the cache fields at zero.
        let openai = UsageSummary {
            input_tokens: 6_000,
            output_tokens: 90,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };
        assert_eq!(openai.prompt_tokens(), 6_000);
    }

    #[test]
    fn model_id_roundtrip() {
        let model = ModelId::sonnet();
        let json = serde_json::to_string(&model).unwrap();
        let decoded: ModelId = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, model);
        assert_eq!(decoded.0, "claude-sonnet-5-5");
    }

    #[test]
    fn message_content_text_serialization() {
        let content = MessageContent::Text("hi".into());
        let json = serde_json::to_string(&content).unwrap();
        assert!(json.contains("Text"));
    }

    #[test]
    fn message_content_tool_call_serialization() {
        let tc = ToolCall {
            id: "1".into(),
            name: "Bash".into(),
            input: serde_json::json!({"command": "ls"}),
        };
        let content = MessageContent::ToolCall(tc);
        let json = serde_json::to_string(&content).unwrap();
        let decoded: MessageContent = serde_json::from_str(&json).unwrap();
        assert!(matches!(decoded, MessageContent::ToolCall(_)));
    }

    #[test]
    fn tool_call_activity_summary_uses_safe_specific_labels() {
        assert_eq!(
            ToolCall::summarize_activity("Read", &serde_json::json!({"file_path":"src/lib.rs"})),
            "Reading src/lib.rs..."
        );
        assert_eq!(
            ToolCall::summarize_activity(
                "Bash",
                &serde_json::json!({"command":"cargo test -p codape-cli"})
            ),
            "Running cargo test -p codape-cli..."
        );
        assert_eq!(
            ToolCall::summarize_activity("Write", &serde_json::json!({"file_path":"src/lib.rs"})),
            "Writing src/lib.rs..."
        );
        assert_eq!(
            ToolCall::summarize_activity("CurrentDir", &serde_json::json!({})),
            "Checking current directory..."
        );
        assert_eq!(
            ToolCall::summarize_activity("ListDir", &serde_json::json!({})),
            "Listing files in current directory..."
        );
    }

    #[test]
    fn tool_call_activity_summary_truncates_long_inputs() {
        let summary = ToolCall::summarize_activity(
            "Bash",
            &serde_json::json!({"command":"cargo test -p codape-cli --test very_long_case_name -- --ignored --nocapture --exact"}),
        );
        assert!(summary.starts_with("Running cargo test -p codape-cli"));
        assert!(summary.ends_with("..."));
        assert!(summary.chars().count() <= 71);
    }
}

#[cfg(test)]
mod context_window_tests {
    use super::*;

    fn overrides(default: Option<usize>, models: &[(&str, usize)]) -> ContextWindowOverrides {
        ContextWindowOverrides {
            default,
            models: models
                .iter()
                .map(|(model, tokens)| ((*model).to_string(), *tokens))
                .collect(),
        }
    }

    #[test]
    fn the_1m_families_report_their_documented_window() {
        for name in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-1",
            "claude-mythos-5",
            "claude-opus-4-8",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
        ] {
            assert_eq!(
                ModelId::table_context_window_for(name),
                CLAUDE_LONG_CONTEXT_WINDOW,
                "{name}"
            );
        }
        assert_eq!(ModelId::opus().context_window(), CLAUDE_LONG_CONTEXT_WINDOW);
        assert_eq!(
            ModelId::sonnet().context_window(),
            CLAUDE_LONG_CONTEXT_WINDOW
        );
        assert_eq!(
            ModelId::haiku().context_window(),
            CLAUDE_LONG_CONTEXT_WINDOW
        );
    }

    /// A bare family name follows the release the binary was built against;
    /// a pinned family and a full id are left alone.
    #[test]
    fn an_alias_names_one_model_and_anything_else_passes_through() {
        assert_eq!(ModelId::from_alias("opus"), ModelId::opus());
        assert_eq!(ModelId::from_alias("OPUS"), ModelId::opus());
        assert_eq!(ModelId::from_alias("  sonnet  "), ModelId::sonnet());
        assert_eq!(ModelId::from_alias("haiku"), ModelId::haiku());
        assert_eq!(
            ModelId::from_alias("opus-4"),
            ModelId("claude-opus-4-6".into())
        );
        assert_eq!(
            ModelId::from_alias("sonnet-4"),
            ModelId("claude-sonnet-4-6".into())
        );
        // A full id is the caller's business, not this table's, and a
        // provider-specific name has to survive unchanged.
        for id in [
            "claude-sonnet-4-5",
            "deepseek/deepseek-v4.1-flash",
            "some-custom-model",
        ] {
            assert_eq!(ModelId::from_alias(id), ModelId(id.into()), "{id}");
        }
    }

    /// The 200k entry is a floor for the rest of the family, not a default
    /// that swallows the newer models listed ahead of it.
    #[test]
    fn older_claude_models_keep_the_200k_floor() {
        for name in [
            "claude-haiku-4-5-20251001",
            "claude-sonnet-4-5",
            "claude-opus-4-5",
            "claude-3-5-haiku-20241022",
        ] {
            assert_eq!(
                ModelId::table_context_window_for(name),
                CLAUDE_CONTEXT_WINDOW,
                "{name}"
            );
        }
    }

    /// Dated releases and aliases must resolve by family, not by exact string.
    #[test]
    fn family_prefix_covers_dated_variants() {
        for name in [
            "claude-sonnet-5-5-20270101",
            "claude-opus-5-5-20270215",
            "claude-3-5-haiku-20241022",
        ] {
            let expected = if name.contains("3-5-haiku") {
                CLAUDE_CONTEXT_WINDOW
            } else {
                CLAUDE_LONG_CONTEXT_WINDOW
            };
            assert_eq!(
                ModelId(name.to_string()).context_window(),
                expected,
                "{name} should resolve to its family's window"
            );
        }
    }

    /// Prefix matching must stop at a separator: a made-up longer version
    /// number is not the same family.
    #[test]
    fn family_matching_requires_a_separator() {
        assert!(family_matches("claude-opus-4-6", "claude-opus-4-6"));
        assert!(family_matches(
            "claude-opus-4-6-20260101",
            "claude-opus-4-6"
        ));
        assert!(!family_matches("claude-opus-4-60", "claude-opus-4-6"));
        assert!(!family_matches("claude-opus-4-6x", "claude-opus-4-6"));
    }

    #[test]
    fn normalization_handles_case_and_provider_prefixes() {
        for name in [
            "CLAUDE-SONNET-5-5",
            "anthropic/claude-sonnet-5-5",
            "models/claude-sonnet-5-5",
            "us.anthropic.claude-sonnet-5-5",
            "claude-sonnet-5-5[1m]",
        ] {
            assert_eq!(
                ModelId::table_context_window_for(name),
                CLAUDE_LONG_CONTEXT_WINDOW,
                "{name} should normalize before matching"
            );
        }
    }

    #[test]
    fn model_table_has_conservative_entries_for_common_gateways() {
        for (name, expected) in [
            ("gpt-4o", 128_000),
            ("gpt-4o-2024-08-06", 128_000),
            ("gpt-4.1-mini", 1_000_000),
            ("gemini-2.5-pro", 1_000_000),
            ("deepseek-chat", 64_000),
            ("llama-3.3-70b-instruct", 128_000),
            ("qwen2.5-72b-instruct", 128_000),
            ("mistral-large-latest", 128_000),
        ] {
            assert_eq!(ModelId::table_context_window_for(name), expected, "{name}");
        }
    }

    /// The bug this guards: an unknown model previously reported 200k, so
    /// compaction would not trigger until ~180k tokens.
    #[test]
    fn unknown_models_are_conservative_not_maximal() {
        for name in ["local-llama-3", "my-gateway-alias", "totally-unknown"] {
            let window = ModelId::table_context_window_for(name);
            assert_eq!(window, UNKNOWN_CONTEXT_WINDOW, "{name}");
            assert!(
                window < CLAUDE_CONTEXT_WINDOW,
                "unknown models must not claim the largest known window"
            );
        }
    }

    /// The v4 family is served behind a 1M window, and it has to be in the
    /// table rather than left to the unknown-model guess. The guess is 32k,
    /// which puts the compaction line at 16k — a session would compact every
    /// few turns against a window thirty times larger, and `retry_ceiling`
    /// refuses to raise a ceiling for a guessed window at all.
    ///
    /// The legacy entries must keep their own values: a `deepseek-v4` prefix
    /// that also swallowed `deepseek-chat` would hand a 64k endpoint a 1M
    /// window and let the engine send requests the provider rejects.
    #[test]
    fn deepseek_v4_is_known_and_the_legacy_endpoints_are_not_shadowed() {
        assert_eq!(
            ModelId::table_context_window_for("deepseek-v4.1-flash"),
            1_000_000
        );
        assert_eq!(table_max_output_tokens("deepseek-v4.1-flash"), Some(32_768));
        for legacy in ["deepseek-chat", "deepseek-reasoner", "deepseek-r1"] {
            assert_eq!(
                ModelId::table_context_window_for(legacy),
                64_000,
                "{legacy}"
            );
        }
        assert_eq!(table_max_output_tokens("deepseek-chat"), Some(8_192));
    }

    #[test]
    fn per_model_env_name_is_sanitized() {
        assert_eq!(
            sanitized_model_env_name("claude-sonnet-4-6"),
            "CLAUDE_SONNET_4_6"
        );
        assert_eq!(sanitized_model_env_name("gpt-4o"), "GPT_4O");
        assert_eq!(
            sanitized_model_env_name("vendor/model.v2"),
            "VENDOR_MODEL_V2"
        );
    }

    /// A router namespace in front of a known family must not cost the model its
    /// window. `z-ai/glm-5.3-flash` fell off the table entirely, and the miss is
    /// not cosmetic: an unresolved name returns `UNKNOWN_CONTEXT_WINDOW` with
    /// `source = Unknown`, `retry_ceiling` refuses to raise a ceiling for a guess,
    /// and a reasoning model that fills its ceiling with thinking then ends the run
    /// as `error_no_output` (`coq-block-bound`, `biped-contact-dynamics`,
    /// `ks-solver-cpp`).
    #[test]
    fn a_gateway_namespace_resolves_through_the_table() {
        let resolver = ContextWindowResolver::default();
        for (name, tokens) in [
            ("z-ai/glm-5.3-flash", 200_000),
            ("openrouter/deepseek-v4.1-flash", 1_000_000),
            ("team-proxy/llama-3.3", 128_000),
        ] {
            let window = resolver.resolve_detailed(name);
            assert_eq!(
                (window.tokens, window.source),
                (tokens, ContextWindowSource::Table),
                "{name} should resolve through its family entry"
            );
        }
    }

    /// A dotted minor version is still the family. The relaxed pass only runs
    /// after the strict one finds nothing, so an explicit dotted entry keeps
    /// winning: `glm-4.6` is listed beside `glm-4` precisely because they are
    /// different models, and `glm-4.6-flash` must not answer to `glm-4`'s 128k.
    #[test]
    fn a_dotted_minor_version_falls_back_to_its_family_after_the_strict_pass() {
        let resolver = ContextWindowResolver::default();
        assert_eq!(
            resolver.resolve_detailed("glm-5.3-flash").tokens,
            200_000,
            "no `glm-5.3` entry exists, so the `glm-5` family answers"
        );
        assert_eq!(
            resolver.resolve_detailed("glm-4.6-flash").tokens,
            200_000,
            "the listed `glm-4.6` entry must win over the relaxed `glm-4` match"
        );
    }

    /// Relaxing matching must not swallow names that merely start like a family.
    /// `glm-5x` is not `glm-5`, and inventing a window for an unknown model is
    /// the failure mode a table cannot afford: an over-large claim silences
    /// compaction until the provider rejects the request.
    #[test]
    fn an_unrelated_model_name_is_still_a_miss() {
        let resolver = ContextWindowResolver::default();
        for name in ["glm-5x", "glm5", "not-a-model-9", "vendor/"] {
            let window = resolver.resolve_detailed(name);
            assert_eq!(
                window.source,
                ContextWindowSource::Unknown,
                "{name} matches no family and must stay a known unknown"
            );
            assert_eq!(window.tokens, UNKNOWN_CONTEXT_WINDOW);
        }
    }

    #[test]
    fn env_per_model_beats_env_global() {
        let env = ContextWindowOverrides::from_env_vars([
            (CONTEXT_WINDOW_ENV, "64000"),
            ("CODAPE_CONTEXT_WINDOW_MY_GATEWAY", "128000"),
        ]);
        let resolver = ContextWindowResolver::new(
            env,
            ContextWindowOverrides::default(),
            ContextWindowOverrides::default(),
            ContextWindowOverrides::default(),
        );

        assert_eq!(resolver.resolve("my-gateway"), 128_000);
        assert_eq!(resolver.resolve("some-other-model"), 64_000);
    }

    #[test]
    fn env_matches_provider_prefixed_and_case_variant_model_names() {
        let env = ContextWindowOverrides::from_env_vars([(
            "CODAPE_CONTEXT_WINDOW_CLAUDE_SONNET_4_6",
            "500000",
        )]);
        let resolver = ContextWindowResolver::new(
            env,
            ContextWindowOverrides::default(),
            ContextWindowOverrides::default(),
            ContextWindowOverrides::default(),
        );

        for name in [
            "claude-sonnet-4-6",
            "CLAUDE-SONNET-4-6",
            "anthropic/claude-sonnet-4-6",
        ] {
            assert_eq!(resolver.resolve(name), 500_000, "{name}");
        }
    }

    /// Source order is authoritative: a higher-priority global default beats a
    /// lower-priority per-model value, while a per-model value beats the global
    /// default inside the same source.
    #[test]
    fn override_chain_precedence_at_every_level() {
        let model = "gateway-alias";

        let resolver = ContextWindowResolver::new(
            overrides(Some(100_000), &[(model, 110_000)]),
            overrides(Some(200_000), &[(model, 210_000)]),
            overrides(Some(300_000), &[(model, 310_000)]),
            overrides(Some(400_000), &[(model, 410_000)]),
        );
        assert_eq!(resolver.resolve(model), 110_000, "env wins");

        let resolver = ContextWindowResolver::new(
            ContextWindowOverrides::default(),
            overrides(Some(200_000), &[(model, 210_000)]),
            overrides(Some(300_000), &[(model, 310_000)]),
            overrides(Some(400_000), &[(model, 410_000)]),
        );
        assert_eq!(resolver.resolve(model), 210_000, "settings wins");

        let resolver = ContextWindowResolver::new(
            ContextWindowOverrides::default(),
            ContextWindowOverrides::default(),
            overrides(Some(300_000), &[(model, 310_000)]),
            overrides(Some(400_000), &[(model, 410_000)]),
        );
        assert_eq!(resolver.resolve(model), 310_000, "client data wins");

        let resolver = ContextWindowResolver::new(
            ContextWindowOverrides::default(),
            ContextWindowOverrides::default(),
            ContextWindowOverrides::default(),
            overrides(Some(400_000), &[(model, 410_000)]),
        );
        assert_eq!(resolver.resolve(model), 410_000, "experiment wins");

        let resolver = ContextWindowResolver::default();
        assert_eq!(
            resolver.resolve("claude-sonnet-4-6"),
            CLAUDE_LONG_CONTEXT_WINDOW,
            "table is the final known source"
        );
        assert_eq!(
            resolver.resolve("claude-sonnet-4-5"),
            CLAUDE_CONTEXT_WINDOW,
            "older families keep the 200k floor"
        );
        assert_eq!(
            resolver.resolve(model),
            UNKNOWN_CONTEXT_WINDOW,
            "unknown falls back conservatively"
        );
    }

    #[test]
    fn global_default_beats_a_lower_source_per_model_value() {
        let resolver = ContextWindowResolver::new(
            overrides(Some(90_000), &[]),
            overrides(None, &[("gateway-alias", 210_000)]),
            ContextWindowOverrides::default(),
            ContextWindowOverrides::default(),
        );
        assert_eq!(
            resolver.resolve("gateway-alias"),
            90_000,
            "env global default outranks a settings per-model value"
        );
    }

    #[test]
    fn invalid_and_zero_values_fall_through() {
        let resolver = ContextWindowResolver::new(
            overrides(Some(0), &[("gateway-alias", 0)]),
            overrides(Some(0), &[("gateway-alias", 0)]),
            overrides(Some(0), &[("gateway-alias", 0)]),
            overrides(Some(0), &[("gateway-alias", 0)]),
        );
        assert_eq!(resolver.resolve("gateway-alias"), UNKNOWN_CONTEXT_WINDOW);

        let env = ContextWindowOverrides::from_env_vars([
            (CONTEXT_WINDOW_ENV, "not-a-number"),
            ("CODAPE_CONTEXT_WINDOW_MY_GATEWAY", "0"),
        ]);
        assert!(env.is_empty());

        let resolver = ContextWindowResolver::new(
            env,
            overrides(Some(0), &[("gateway-alias", 0)]),
            ContextWindowOverrides::default(),
            overrides(Some(123_000), &[]),
        );
        assert_eq!(
            resolver.resolve("gateway-alias"),
            123_000,
            "a valid lower source is used after invalid higher ones"
        );
    }

    #[test]
    fn client_data_json_uses_the_documented_shape() {
        let overrides = ContextWindowOverrides::from_json_str(
            r#"{
                "default": 64000,
                "models": {
                    "my-gateway-alias": 128000,
                    "claude-sonnet-4-6": 200000,
                    "zero-is-ignored": 0
                }
            }"#,
        )
        .unwrap();

        assert_eq!(overrides.resolve("my-gateway-alias"), Some(128_000));
        assert_eq!(overrides.resolve("claude-sonnet-4-6"), Some(200_000));
        // The zero entry is dropped, so the model falls through to the
        // source's default rather than disabling compaction.
        assert_eq!(overrides.resolve("zero-is-ignored"), Some(64_000));
        assert_eq!(overrides.resolve("other"), Some(64_000));
    }

    #[test]
    fn client_data_map_matches_normalized_keys() {
        let overrides = overrides(None, &[("anthropic/claude-sonnet-4-6", 210_000)]);
        assert_eq!(
            overrides.resolve("claude-sonnet-4-6"),
            Some(210_000),
            "provider-prefixed map keys still match the bare model name"
        );
    }

    /// The file a second session reads must keep everything the first one
    /// knew, not just the entry being written.
    #[test]
    fn remembering_a_window_keeps_the_other_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context_windows.json");
        std::fs::write(
            &path,
            r#"{"default": 64000, "models": {"my-gateway-alias": 128000}}"#,
        )
        .unwrap();

        ContextWindowOverrides::remember_provider_window("claude-sonnet-4-6", 213_462, &path)
            .unwrap();

        let written = ContextWindowOverrides::from_json_file(&path).expect("still valid JSON");
        assert_eq!(written.resolve("claude-sonnet-4-6"), Some(213_462));
        assert_eq!(
            written.resolve("my-gateway-alias"),
            Some(128_000),
            "the entry that was already there was dropped"
        );
        assert_eq!(written.default, Some(64_000), "the default was dropped");
    }

    /// Writing the same window twice is not an error and does not disturb the
    /// file, so a session that is rejected twice is not a special case.
    #[test]
    fn remembering_the_same_window_twice_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context_windows.json");

        ContextWindowOverrides::remember_provider_window("m", 200_000, &path).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        ContextWindowOverrides::remember_provider_window("m", 200_000, &path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
    }

    /// A window learned here is the *lowest*-priority remembered source: the
    /// environment and settings still decide when they say anything.
    #[test]
    fn a_remembered_window_loses_to_the_environment_and_settings() {
        let mut client_data = ContextWindowOverrides::default();
        client_data.models.insert("m".into(), 213_462);

        let from_client_data = ContextWindowResolver {
            client_data,
            ..ContextWindowResolver::default()
        };
        assert_eq!(from_client_data.resolve_detailed("m").tokens, 213_462);

        let mut settings = ContextWindowOverrides::default();
        settings.models.insert("m".into(), 128_000);
        let with_settings = ContextWindowResolver {
            settings,
            ..from_client_data
        };
        assert_eq!(with_settings.resolve_detailed("m").tokens, 128_000);

        let mut env = ContextWindowOverrides::default();
        env.models.insert("M".into(), 200_000);
        let with_env = ContextWindowResolver {
            env,
            ..with_settings
        };
        assert_eq!(with_env.resolve_detailed("m").tokens, 200_000);
    }

    /// The rename is what makes a half-written file impossible; a reader in
    /// another session must never see the truncated document.
    #[test]
    fn a_remembered_window_leaves_no_temporary_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context_windows.json");
        ContextWindowOverrides::remember_provider_window("m", 200_000, &path).unwrap();

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["context_windows.json".to_string()], "{names:?}");
    }

    /// A missing config directory is created, so the first learned window on a
    /// fresh machine is remembered rather than warned about.
    #[test]
    fn remembering_a_window_creates_the_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("context_windows.json");
        ContextWindowOverrides::remember_provider_window("m", 200_000, &path).unwrap();
        assert!(path.exists());
    }

    // ─── Learned token ratios ───────────────────────────────────────────────

    /// A provider that counts 30 % more than `chars / 4` makes a budget shrink
    /// by the same factor: a 100 K heuristic target names ~77 K provider
    /// tokens, so a strategy told 77 K trims to the real landing line.
    #[test]
    fn a_denser_provider_ratio_shrinks_the_budget() {
        let ratio = LearnedTokenRatio::from_sample(130_000, 100_000).expect("a usable sample");
        assert_eq!(ratio.translate(100_000), 76_923);
    }

    /// The other direction: prose-heavy traffic can be *lighter* than the
    /// heuristic, and the provider then has room for a larger history. Holding
    /// the budget fixed there compacts context the provider still accepts.
    #[test]
    fn a_sparser_provider_ratio_grows_the_budget() {
        let ratio = LearnedTokenRatio::from_sample(80_000, 100_000).expect("a usable sample");
        assert_eq!(ratio.translate(100_000), 125_000);
    }

    /// Samples that cannot inform a ratio are dropped rather than folded in:
    /// tiny requests are scaffolding, and a ratio outside the band means the
    /// usage report was not about the request that was guessed.
    #[test]
    fn implausible_or_tiny_samples_are_rejected() {
        assert!(LearnedTokenRatio::from_sample(10_000, 500).is_none());
        assert!(LearnedTokenRatio::from_sample(500, 10_000).is_none());
        assert!(LearnedTokenRatio::from_sample(900_000, 100_000).is_none());
        assert!(LearnedTokenRatio::from_sample(20_000, 100_000).is_none());
        assert_eq!(LearnedTokenRatio::default().translate(100_000), 100_000);
    }

    /// The file keeps every model and accumulates repeated observations, so a
    /// second session starts with the ratio the first one learned.
    #[test]
    fn remembering_a_ratio_merges_and_survives_a_new_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token_ratios.json");
        std::fs::write(&path, r#"{"models": {"other": {"provider_tokens": 130000, "heuristic_tokens": 100000, "samples": 1}}}"#).unwrap();

        let sample = LearnedTokenRatio::from_sample(130_000, 100_000).unwrap();
        let first = TokenRatioStore::remember_token_ratio("m", sample, &path).unwrap();
        assert_eq!(first.samples, 1);
        let second = TokenRatioStore::remember_token_ratio("m", sample, &path).unwrap();
        assert_eq!(second.samples, 2);

        let written = TokenRatioStore::from_json_file(&path).expect("still valid JSON");
        let stored = written.resolve("m").expect("the ratio survived");
        assert_eq!(stored.provider_tokens, 260_000);
        assert_eq!(stored.heuristic_tokens, 200_000);
        assert!(
            written.resolve("other").is_some(),
            "another entry was dropped"
        );
        assert!(
            !path.with_extension("json.tmp").exists(),
            "a temporary file was left behind"
        );
    }

    /// Router prefixes are stripped on both sides, so a ratio recorded behind
    /// one endpoint answers for the bare model name later.
    #[test]
    fn a_ratio_is_matched_through_router_prefixes() {
        let mut store = TokenRatioStore::default();
        store.models.insert(
            "deepseek/deepseek-v4.1-flash".into(),
            LearnedTokenRatio::from_sample(130_000, 100_000).unwrap(),
        );
        let resolved = store.resolve("deepseek-v4.1-flash").expect("normalized");
        assert_eq!(
            resolved,
            LearnedTokenRatio::from_sample(130_000, 100_000).unwrap()
        );
    }

    /// Old samples fade so a model whose payload mix changed is not pinned to
    /// its first sessions forever. The ratio itself is preserved by halving.
    #[test]
    fn a_ratio_decays_once_the_totals_get_large() {
        let sample = LearnedTokenRatio::from_sample(200_000, 100_000).unwrap();
        let mut ratio = LearnedTokenRatio::default();
        for _ in 0..21 {
            ratio.merge(sample);
        }
        assert!(ratio.provider_tokens <= TOKEN_RATIO_DECAY_TOKENS);
        assert_eq!(ratio.samples, 10, "the sample count halves with the totals");
        assert!((ratio.ratio() - 2.0).abs() < 1e-9);
    }
}
