//! Anthropic API client with retry and model routing.

use crate::prompt::PromptCompiler;
use crate::provider::{ProviderApiStyle, ReasoningEffortSupport, ResolvedProviderProfile};
use crate::tool_executor::ToolInfo;
use crate::types::{ModelId, ThinkingBlock, ThinkingEncoding, ToolCall, UsageSummary};
use futures::Stream;
use futures::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::pin::Pin;
use thiserror::Error;
use tokio::time::{Duration, sleep};
use uuid::Uuid;

/// Errors from API operations.
#[derive(Debug, Error)]
pub enum ApiError {
    /// HTTP request failed.
    #[error("HTTP error: {0}")]
    Http(String),
    /// The request never completed: no connection, or no answer in time.
    ///
    /// Separate from [`Self::Http`] because whether to try again is a question
    /// about *how* it failed, and that is not something the message text can
    /// be trusted to answer — the retry decision used to be
    /// `message.contains("timeout") || message.contains("connect")`, so a
    /// rewording in the HTTP client would have quietly stopped retrying.
    #[error("transport error ({kind}): {message}")]
    Transport {
        /// What kind of failure it was, coarsely.
        kind: TransportError,
        /// The triage class, from the facts of the failure (see
        /// [`classify_transport_facts`]). Finer than `kind` because the retry
        /// decision needs to tell a cut-off stream from a certificate the
        /// server will reject again.
        class: ErrorClass,
        /// The underlying message, for a person.
        message: String,
    },
    /// Authentication failed or missing API key.
    #[error("authentication error: {0}")]
    Auth(String),
    /// API returned an error status.
    #[error("API error ({status}): {message}")]
    Response {
        /// HTTP status code.
        status: u16,
        /// Error message from API.
        message: String,
    },
    /// Provider rejected the request because of access policy.
    #[error("access policy error: {0}")]
    AccessPolicy(String),
    /// Retry attempts exhausted.
    ///
    /// The last failure is part of the message, not only of the struct. It
    /// used to be dropped here, and the chain after this one flattens the
    /// error into a string — `ProviderError::Unavailable` carries no cause,
    /// so `provider_error_to_api` rebuilds an `ApiError::Http` from the text
    /// alone. By the time an operator sees "retry exhausted after 4
    /// attempts", the reason it exhausted has been erased at this line, and
    /// a rate limit is indistinguishable from a dropped connection.
    #[error("retry exhausted after {attempts} attempts: {last_error_message}")]
    RetryExhausted {
        /// Number of retry attempts.
        attempts: u32,
        /// The last error message encountered.
        last_error_message: String,
    },
    /// Invalid model identifier.
    #[error("invalid model: {0}")]
    InvalidModel(String),
}

impl Clone for ApiError {
    fn clone(&self) -> Self {
        match self {
            Self::Http(msg) => Self::Http(msg.clone()),
            Self::Transport {
                kind,
                class,
                message,
            } => Self::Transport {
                kind: *kind,
                class: *class,
                message: message.clone(),
            },
            Self::Auth(msg) => Self::Auth(msg.clone()),
            Self::Response { status, message } => Self::Response {
                status: *status,
                message: message.clone(),
            },
            Self::AccessPolicy(msg) => Self::AccessPolicy(msg.clone()),
            Self::RetryExhausted {
                attempts,
                last_error_message,
            } => Self::RetryExhausted {
                attempts: *attempts,
                last_error_message: last_error_message.clone(),
            },
            Self::InvalidModel(msg) => Self::InvalidModel(msg.clone()),
        }
    }
}

/// How a request failed at the transport level.
///
/// Coarse on purpose. Other subsystems read this bucket to answer one
/// question — did it time out, did it fail to connect, or something else —
/// and the finer answer lives on [`ApiError::Transport::class`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    /// The far side did not answer in time.
    Timeout,
    /// The connection could not be established — or was dropped.
    Connect,
    /// Something else went wrong getting the request out or the answer back.
    Other,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("timeout"),
            Self::Connect => f.write_str("connect"),
            Self::Other => f.write_str("other"),
        }
    }
}

// ─── Provider error triage ──────────────────────────────────────────────────

/// The class a provider failure falls into.
///
/// This is the table the retry decision reads. Every class is settled by a
/// *fact* about the failure — a predicate the HTTP client offers about itself
/// (`is_timeout`, `is_body`, `is_connect`, …), an HTTP status, or the
/// [`std::io::ErrorKind`] at the bottom of the source chain — never by
/// matching the error's wording. That property is the point: the previous
/// retry rule read the message, so a rewording in the HTTP client silently
/// changed whether a request was retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// TLS handshake or certificate failure. Sending the same request again
    /// fails the same way.
    Ssl,
    /// The host name could not be resolved. Worth another try — resolution
    /// failures are as often a blip as a bad name.
    Dns,
    /// The connection was refused, reset, or dropped.
    Connection,
    /// The far side did not answer in time.
    Timeout,
    /// The response body was cut off part-way through the stream.
    Stream,
    /// A response arrived but could not be decoded. The bytes are what they
    /// are, so re-asking does not help.
    Decode,
    /// The provider asked us to slow down (HTTP 429).
    RateLimit,
    /// The provider failed on its side (HTTP 5xx).
    Server,
    /// Credentials were missing or rejected (HTTP 401/403).
    Auth,
    /// The request was refused by the provider's access policy.
    AccessPolicy,
    /// The input does not fit the model's context window. Retrying the same
    /// request fails the same way; the fix is to compact first. The provider's
    /// message is the only authoritative statement of the real window, so the
    /// engine reads the limit out of it.
    ContextOverflow,
    /// The request itself was wrong (bad model, bad shape, other 4xx).
    InvalidRequest,
    /// Not classified.
    Unknown,
}

impl std::fmt::Display for ErrorClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Ssl => "ssl",
            Self::Dns => "dns",
            Self::Connection => "connection",
            Self::Timeout => "timeout",
            Self::Stream => "stream",
            Self::Decode => "decode",
            Self::RateLimit => "rate limit",
            Self::Server => "server",
            Self::Auth => "auth",
            Self::AccessPolicy => "access policy",
            Self::ContextOverflow => "context overflow",
            Self::InvalidRequest => "invalid request",
            Self::Unknown => "unknown",
        };
        f.write_str(name)
    }
}

impl ErrorClass {
    /// The coarse [`TransportError`] bucket this class belongs to.
    ///
    /// Only meaningful for the classes a transport failure produces; the
    /// others fall to `Other`.
    #[must_use]
    pub const fn transport_kind(self) -> TransportError {
        match self {
            Self::Timeout => TransportError::Timeout,
            // Both are connection-stage failures, and both are worth another
            // try, which is what the coarse bucket says.
            Self::Dns | Self::Connection => TransportError::Connect,
            // A certificate the server will reject again, a body that will
            // not decode, an unclassified failure: none of them are "connect".
            Self::Ssl
            | Self::Stream
            | Self::Decode
            | Self::Unknown
            | Self::RateLimit
            | Self::Server
            | Self::Auth
            | Self::AccessPolicy
            | Self::ContextOverflow
            | Self::InvalidRequest => TransportError::Other,
        }
    }
}

/// What to do about a classified failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAction {
    /// Try again after a backoff.
    Retry,
    /// Try again, but back off further: the provider has told us to slow down,
    /// and retrying a rate limit at the old pace is how a soft limit becomes
    /// a hard one.
    RetryAfterRateLimit,
    /// Do not try again. The same request will fail the same way.
    Fail,
}

/// A classified failure and the decision it implies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorTriage {
    /// What kind of failure it was.
    pub class: ErrorClass,
    /// Whether and how to try again.
    pub action: RetryAction,
}

impl ErrorTriage {
    /// Whether this failure should be retried.
    #[must_use]
    pub const fn is_retry(&self) -> bool {
        !matches!(self.action, RetryAction::Fail)
    }
}

/// The structured facts a transport failure is classified from.
///
/// `reqwest::Error` answers these about itself; nothing here is read out of
/// an error message. `io_kind` is the one fact the HTTP client does not
/// expose directly — the [`std::io::Error`] underneath a connect failure
/// still carries a kind, and that is how a TLS/certificate failure is told
/// from a name that would not resolve without matching on text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransportFacts {
    /// The request timed out.
    pub timeout: bool,
    /// The response body failed mid-stream.
    pub body: bool,
    /// The response body could not be decoded.
    pub decode: bool,
    /// The connection could not be established.
    pub connect: bool,
    /// The request itself failed.
    pub request: bool,
    /// The kind of the `io::Error` at the bottom of the source chain, if any.
    pub io_kind: Option<std::io::ErrorKind>,
}

/// Classify a transport failure from its facts.
///
/// The order matters: a timeout is a timeout whatever else is also true, and
/// a body that failed after a response arrived is a stream failure rather
/// than a connect failure.
#[must_use]
pub fn classify_transport_facts(facts: TransportFacts) -> ErrorClass {
    if facts.timeout {
        return ErrorClass::Timeout;
    }
    // A response body cut before its declared end is a stream failure, not a
    // decode failure: the bytes were valid, there were just fewer of them.
    // The HTTP client reports it as `decode` with an `UnexpectedEof` at the
    // bottom; classifying that as `Decode` made every cut stream
    // non-retryable and left the mid-stream recovery path unreachable.
    if (facts.body || facts.decode) && facts.io_kind == Some(std::io::ErrorKind::UnexpectedEof) {
        return ErrorClass::Stream;
    }
    if facts.decode {
        return ErrorClass::Decode;
    }
    if facts.body {
        return ErrorClass::Stream;
    }
    if facts.connect || facts.request {
        return match facts.io_kind {
            // A handshake or certificate failure surfaces as a data-validity
            // error, not as a plain connection refusal.
            Some(std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof) => {
                ErrorClass::Ssl
            }
            // Name resolution failed.
            Some(std::io::ErrorKind::NotFound) => ErrorClass::Dns,
            _ => ErrorClass::Connection,
        };
    }
    ErrorClass::Unknown
}

/// The kind of the `std::io::Error` at the bottom of an error's source chain.
fn io_error_kind(error: &(dyn std::error::Error + 'static)) -> Option<std::io::ErrorKind> {
    let mut source = error.source();
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return Some(io.kind());
        }
        source = err.source();
    }
    None
}

/// Classify an [`ApiError`].
#[must_use]
pub fn classify_error(error: &ApiError) -> ErrorClass {
    match error {
        // The class was settled when the error was built, from the facts the
        // HTTP client reported about itself.
        ApiError::Transport { class, .. } => *class,
        ApiError::Auth(_) => ErrorClass::Auth,
        ApiError::AccessPolicy(_) => ErrorClass::AccessPolicy,
        ApiError::Response { status, message } => match status {
            401 | 403 => ErrorClass::Auth,
            429 => ErrorClass::RateLimit,
            500..=599 => ErrorClass::Server,
            // A 4xx that says the input is too large is not a malformed
            // request: the request is well-formed and will be accepted once
            // the context is compacted.
            _ if crate::context_overflow::detect(message).is_some() => ErrorClass::ContextOverflow,
            _ => ErrorClass::InvalidRequest,
        },
        ApiError::InvalidModel(_) => ErrorClass::InvalidRequest,
        // A failure we built ourselves, or one whose cause is a retry loop
        // that already ran out: neither is a classification of the provider.
        ApiError::Http(_) | ApiError::RetryExhausted { .. } => ErrorClass::Unknown,
    }
}

/// The triage decision for a failure: its class, and whether to try again.
#[must_use]
pub fn triage(error: &ApiError) -> ErrorTriage {
    let class = classify_error(error);
    let action = match class {
        ErrorClass::Timeout
        | ErrorClass::Dns
        | ErrorClass::Connection
        | ErrorClass::Stream
        | ErrorClass::Server => RetryAction::Retry,
        ErrorClass::RateLimit => RetryAction::RetryAfterRateLimit,
        ErrorClass::Ssl
        | ErrorClass::Decode
        | ErrorClass::Auth
        | ErrorClass::AccessPolicy
        | ErrorClass::ContextOverflow
        | ErrorClass::InvalidRequest
        | ErrorClass::Unknown => RetryAction::Fail,
    };
    ErrorTriage { class, action }
}

/// The floor for the backoff after a rate limit.
///
/// The provider has said to slow down; the exponential schedule alone would
/// come back too soon.
pub const RATE_LIMIT_BACKOFF_FLOOR: Duration = Duration::from_secs(5);

/// The delay before the next attempt, from the classification.
///
/// `attempt` is 1 for the first retry. The exponential schedule is unchanged
/// from before — only a rate limit's floor is new.
#[must_use]
pub fn retry_backoff_for(attempt: u32, base: Duration, triage: &ErrorTriage) -> Duration {
    let shift = attempt.saturating_sub(1).min(16);
    let exponential = base.saturating_mul(1u32 << shift);
    match triage.action {
        RetryAction::RetryAfterRateLimit => exponential.max(RATE_LIMIT_BACKOFF_FLOOR),
        RetryAction::Retry | RetryAction::Fail => exponential,
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        // Asked of the error itself rather than read out of its message.
        let facts = TransportFacts {
            timeout: e.is_timeout(),
            body: e.is_body(),
            decode: e.is_decode(),
            connect: e.is_connect(),
            request: e.is_request(),
            io_kind: io_error_kind(&e),
        };
        tracing::debug!(
            ?facts,
            message = %e,
            "classified a transport failure"
        );
        let class = classify_transport_facts(facts);
        Self::Transport {
            kind: class.transport_kind(),
            class,
            message: e.to_string(),
        }
    }
}

/// How much reasoning a provider should spend on a request.
///
/// The value is provider-neutral: each provider maps it onto whatever control
/// its API actually exposes (an Anthropic thinking budget, an OpenAI-compatible
/// `reasoning_effort` field). A provider with no equivalent omits it and says
/// so rather than silently dropping the request — see
/// [`ResolvedProviderProfile::reasoning_effort_support`].
///
/// The five levels are the ones the Messages API documents for
/// `output_config.effort`. A model does not necessarily accept all of them:
/// `xhigh` and `max` are newer than the rest, and which models take which is
/// recorded in the effort table this crate resolves against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Spend as little as possible.
    Low,
    /// The provider's middle setting.
    Medium,
    /// Spend as much as the provider allows by default.
    High,
    /// Extended capability for long-horizon agentic work.
    XHigh,
    /// No constraint on token spending.
    Max,
}

impl ReasoningEffort {
    /// Every level, cheapest first.
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::XHigh, Self::Max];

    /// The wire spelling accepted by the CLI and by OpenAI-style APIs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Position in the ordering, used to step down to a supported level.
    #[must_use]
    const fn rank(self) -> u8 {
        match self {
            Self::Low => 0,
            Self::Medium => 1,
            Self::High => 2,
            Self::XHigh => 3,
            Self::Max => 4,
        }
    }

    /// Parse the CLI spelling, case-insensitively.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    /// The Anthropic extended-thinking budget for this level.
    ///
    /// Anthropic requires a budget of at least 1024 tokens, so `Low` is the
    /// floor rather than something smaller. The top two levels only reach here
    /// on a model that still uses the budget encoding, and effort composes with
    /// the budget there.
    #[must_use]
    pub const fn anthropic_thinking_budget(self) -> u32 {
        match self {
            Self::Low => 1024,
            Self::Medium => 4096,
            Self::High => 16_384,
            Self::XHigh => 32_768,
            Self::Max => 65_536,
        }
    }
}

/// The extended-thinking budget a session with no effort of its own gets.
///
/// An uncapped reasoning allowance lets a thinking model spend the whole
/// output ceiling reasoning and never act: a recorded run produced five
/// 32k-token thinking walls and no tool call, and a second stalled the same
/// way — while the same model through a reference harness, whose budget
/// measures ~10k tokens, worked normally. The default mirrors that budget.
/// An explicit effort (`--effort` / settings) overrides it with the
/// effort-mapped budget, and a model whose thinking encoding has no budget
/// (the adaptive encoding) is left untouched.
pub const DEFAULT_THINKING_BUDGET_TOKENS: u32 = 10_240;

impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReasoningEffort {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| {
            format!(
                "invalid reasoning effort '{value}': expected one of low, medium, high, xhigh, max"
            )
        })
    }
}

/// Whether a model accepts this `output_config.effort` level.
///
/// `low`/`medium`/`high` are accepted by every model that supports effort at
/// all. `xhigh` arrived with the 5.x generation and Opus 4.7, and `max` with
/// 4.6; sending a level a model does not have is a 400, so the caller steps
/// down rather than passing it through.
fn model_supports_effort(model: &ModelId, effort: ReasoningEffort) -> bool {
    const XHIGH: &[&str] = &[
        "claude-fable-5",
        "claude-mythos-5",
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-haiku-5",
        "claude-opus-4-7",
        "claude-opus-4-8",
    ];
    const XHIGH_AND_MAX: &[&str] = &["claude-opus-4-6", "claude-sonnet-4-6"];
    let name = crate::types::normalized_model_name(&model.0);
    match effort {
        ReasoningEffort::Low | ReasoningEffort::Medium | ReasoningEffort::High => true,
        ReasoningEffort::XHigh => XHIGH
            .iter()
            .any(|prefix| crate::types::family_matches(&name, prefix)),
        ReasoningEffort::Max => XHIGH
            .iter()
            .chain(XHIGH_AND_MAX.iter())
            .any(|prefix| crate::types::family_matches(&name, prefix)),
    }
}

/// The highest level at or below `effort` that the model accepts.
fn supported_effort(model: &ModelId, effort: ReasoningEffort) -> Option<ReasoningEffort> {
    (0..=effort.rank())
        .rev()
        .map(|rank| ReasoningEffort::ALL[usize::from(rank)])
        .find(|candidate| model_supports_effort(model, *candidate))
}

/// The environment variable that overrides the prompt-caching setting.
///
/// Set it to `0`/`false` to stop sending `cache_control` breakpoints, or to
/// `1`/`true` to force them on. The variable wins over the settings file.
pub const PROMPT_CACHING_ENV: &str = "CODAPE_PROMPT_CACHING";

/// Parse a prompt-caching override, returning `None` for "not specified".
///
/// An unrecognised value is left unset rather than guessed at, so a typo does
/// not silently change billing behaviour.
#[must_use]
pub fn parse_prompt_caching(value: Option<&str>) -> Option<bool> {
    match value?.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" | "disabled" => Some(false),
        "1" | "true" | "yes" | "on" | "enabled" => Some(true),
        _ => None,
    }
}

/// Resolve whether prompt caching is enabled.
///
/// The environment override wins over the settings value, which wins over the
/// default (enabled). Prompt caching is only ever applied by the
/// Anthropic-protocol client; OpenAI-compatible providers ignore this flag and
/// cache automatically.
#[must_use]
pub fn prompt_caching_enabled(settings_value: Option<bool>, env_value: Option<&str>) -> bool {
    parse_prompt_caching(env_value)
        .or(settings_value)
        .unwrap_or(true)
}

/// Configuration for the API client.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Anthropic API key.
    pub api_key: String,
    /// Base URL for the API (default: <https://api.anthropic.com>).
    pub base_url: String,
    /// Set when this endpoint is a cloud provider rather than Anthropic's own
    /// API: it decides the request path, the body, and the authentication.
    pub cloud: Option<crate::providers::cloud::CloudEndpoint>,
    /// Maximum number of retry attempts for transient failures.
    pub max_retries: u32,
    /// Initial backoff duration for retries.
    pub retry_backoff: Duration,
    /// Request timeout in seconds (0 = use reqwest default).
    pub request_timeout_secs: u64,
    /// Provider interaction profile hint (e.g. "dashscope", "kimi", "anthropic").
    pub provider_profile: Option<String>,
    /// Extra request headers appended to provider requests.
    pub custom_headers: BTreeMap<String, String>,
    /// Metadata policy for outgoing requests.
    pub metadata_policy: MetadataPolicy,
    /// Optional explicit session id for request headers and metadata.
    pub session_id: Option<String>,
    /// Optional explicit device id for request metadata.
    pub device_id: Option<String>,
    /// Client name used in identity headers.
    pub client_name: String,
    /// Per-request context propagated from the engine.
    pub request_context: Option<RequestContext>,
    /// Default reasoning effort for requests made with this client.
    ///
    /// A per-request value on [`RequestContext`] wins over this default; see
    /// [`ApiConfig::effective_reasoning_effort`].
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Whether to attach ephemeral `cache_control` breakpoints to requests.
    ///
    /// Resolved from [`PROMPT_CACHING_ENV`] and the `prompt_caching` setting;
    /// see [`prompt_caching_enabled`]. Only the Anthropic-protocol client acts
    /// on it.
    pub prompt_caching: bool,
}

/// Controls how request metadata is attached to provider requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataPolicy {
    /// Do not attach metadata.
    None,
    /// Attach session-level metadata.
    Session,
}

/// Per-request context propagated from the engine/orchestrator into provider transport.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestContext {
    /// Session identifier.
    pub session_id: Option<String>,
    /// Device identifier.
    pub device_id: Option<String>,
    /// Turn identifier within the session.
    pub turn_id: Option<String>,
    /// Optional agent identifier for forked/background flows.
    pub agent_id: Option<String>,
    /// Request correlation id.
    pub request_id: Option<String>,
    /// Provider-specific hints for shaping the transport.
    pub provider_hints: BTreeMap<String, String>,
}

/// The `provider_hints` key that carries [`ReasoningEffort`].
///
/// The effort rides in the existing hint map so it reaches providers through
/// the plumbing that already propagates [`RequestContext`] end to end, without
/// widening the struct (and every literal that builds it).
pub const REASONING_EFFORT_HINT: &str = "reasoning_effort";

impl RequestContext {
    /// The reasoning effort requested for this turn, if any.
    #[must_use]
    pub fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.provider_hints
            .get(REASONING_EFFORT_HINT)
            .and_then(|value| ReasoningEffort::parse(value))
    }

    /// Request a reasoning effort for this turn.
    pub fn set_reasoning_effort(&mut self, effort: ReasoningEffort) {
        self.provider_hints.insert(
            REASONING_EFFORT_HINT.to_string(),
            effort.as_str().to_string(),
        );
    }
}

impl ApiConfig {
    /// Create a config with the given API key and defaults.
    #[must_use]
    pub fn new(api_key: String) -> Self {
        Self {
            api_key,
            base_url: "https://api.anthropic.com".into(),
            cloud: None,
            max_retries: 3,
            retry_backoff: Duration::from_secs(1),
            request_timeout_secs: 120,
            provider_profile: std::env::var("CODAPE_PROVIDER_PROFILE").ok(),
            custom_headers: parse_custom_headers_env(),
            metadata_policy: MetadataPolicy::Session,
            session_id: std::env::var("CODAPE_SESSION_ID").ok(),
            device_id: std::env::var("CODAPE_DEVICE_ID").ok(),
            client_name: "cli".into(),
            request_context: None,
            reasoning_effort: None,
            prompt_caching: prompt_caching_enabled(
                None,
                std::env::var(PROMPT_CACHING_ENV).ok().as_deref(),
            ),
        }
    }

    /// Create a config with custom settings.
    #[must_use]
    pub const fn with_retries(mut self, max_retries: u32, backoff: Duration) -> Self {
        self.max_retries = max_retries;
        self.retry_backoff = backoff;
        self
    }

    /// Set the request timeout.
    #[must_use]
    pub const fn with_timeout(mut self, secs: u64) -> Self {
        self.request_timeout_secs = secs;
        self
    }

    /// Set the provider profile hint.
    #[must_use]
    pub fn with_provider_profile(mut self, profile: impl Into<String>) -> Self {
        self.provider_profile = Some(profile.into());
        self
    }

    /// Add a custom header.
    #[must_use]
    pub fn with_custom_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.custom_headers.insert(key.into(), value.into());
        self
    }

    /// Set metadata policy.
    #[must_use]
    pub const fn with_metadata_policy(mut self, policy: MetadataPolicy) -> Self {
        self.metadata_policy = policy;
        self
    }

    /// Set an explicit session id.
    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Set an explicit device id.
    #[must_use]
    pub fn with_device_id(mut self, device_id: impl Into<String>) -> Self {
        self.device_id = Some(device_id.into());
        self
    }

    /// Attach per-request context propagated from the engine.
    #[must_use]
    pub fn with_request_context(mut self, context: RequestContext) -> Self {
        self.request_context = Some(context);
        self
    }

    /// Set the default reasoning effort for this client.
    #[must_use]
    pub const fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = Some(effort);
        self
    }

    /// Enable or disable Anthropic prompt-caching breakpoints.
    #[must_use]
    pub const fn with_prompt_caching(mut self, enabled: bool) -> Self {
        self.prompt_caching = enabled;
        self
    }

    /// The reasoning effort to apply to a request.
    ///
    /// A value carried on the per-request [`RequestContext`] wins over the
    /// client default, because the caller that built the context is the one
    /// that knows about *this* turn.
    #[must_use]
    pub fn effective_reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.request_context
            .as_ref()
            .and_then(RequestContext::reasoning_effort)
            .or(self.reasoning_effort)
    }
}

/// Result from a non-streaming API call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiResponse {
    /// The text content from the assistant.
    pub content: String,
    /// Tool calls extracted from structured API blocks.
    pub tool_calls: Vec<ToolCall>,
    /// Token usage summary.
    pub usage: UsageSummary,
    /// Whether the response was stopped due to token limit.
    pub stop_reason: String,
    /// A thinking block the provider requires to be passed back, if any.
    pub thinking: Option<ThinkingBlock>,
    /// Blocks the provider produced by running its own tools, each paired
    /// with the number of text bytes that preceded it.
    ///
    /// Empty for a provider that runs nothing, and for a request that
    /// declared no server tools. They are carried separately from `content`
    /// because they are not text: each one goes back into the assistant turn
    /// verbatim, in the position the provider emitted it. The offset is what
    /// reconstructs that position — `content` is one flat string, and a block
    /// written after all of it is a different turn.
    pub server_blocks: Vec<(usize, serde_json::Value)>,
}

/// Result from a streaming API call.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// A text delta chunk.
    TextDelta(String),
    /// A thinking delta chunk from an extended-thinking block.
    ThinkingDelta(String),
    /// A signature delta chunk for the current thinking block.
    SignatureDelta(String),
    /// A tool call block start.
    ToolCallBlockStart {
        /// Tool call ID.
        id: String,
        /// Tool name.
        name: String,
    },
    /// A tool call input delta.
    ToolCallInputDelta {
        /// Tool call ID.
        id: String,
        /// JSON input delta fragment.
        delta: String,
    },
    /// A tool call block completed.
    ToolCallBlockEnd {
        /// Tool call ID.
        id: String,
        /// Complete JSON input.
        input: serde_json::Value,
    },
    /// A complete block from a tool the provider ran itself.
    ///
    /// Server-tool blocks are not streamed as deltas the way a client tool's
    /// input is: the provider runs the call and emits the finished
    /// `server_tool_use` / `web_search_tool_result` / `…_tool_result` block in
    /// one piece. Nothing local executes it — it is carried so the assistant
    /// turn can be sent back whole, which is what the next request requires.
    ServerBlock(serde_json::Value),
    /// Token usage summary (emitted at end of stream).
    UsageSummary(UsageSummary),
    /// Provider stop reason observed at end of stream
    /// ("end_turn", "max_tokens", "tool_use", "length", ...).
    StopReason(String),
    /// Stream completed.
    StreamEnd,
    /// Error during streaming.
    Error(ApiError),
}

/// Trait for API clients.
///
/// This abstraction allows swapping between different API providers
/// or mocking for tests.
#[async_trait::async_trait]
pub trait ApiClient: Send + Sync {
    /// Clone the trait object into a boxed clone.
    fn clone_box(&self) -> Box<dyn ApiClient>;

    /// Clone the client with per-request context.
    fn with_request_context(&self, _context: RequestContext) -> Box<dyn ApiClient> {
        self.clone_box()
    }

    /// Send a non-streaming message to the API.
    async fn create_message(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError>;

    /// Send a streaming message to the API.
    ///
    /// Returns a stream of `StreamEvent` values.
    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>>;

    /// Whether this transport can carry provider-run tool declarations.
    ///
    /// A `server_tool_use` block only exists on the provider's own Messages
    /// API: a gateway that merely speaks the same JSON would either reject the
    /// versioned type or accept it and never run the tool, and an
    /// OpenAI-compatible endpoint has no encoding for it at all. Off by
    /// default, so a transport that says nothing keeps the request it always
    /// sent.
    fn supports_server_tools(&self) -> bool {
        false
    }
}

/// An [`ApiClient`] that stamps a reasoning effort onto every request context.
///
/// The engine builds a fresh [`RequestContext`] per turn and knows nothing
/// about `--effort`; this wrapper sits in front of the provider router and adds
/// the effort to each context as it goes past. It does not overwrite an effort
/// a caller already set, so a future per-turn override still wins.
pub struct EffortClient {
    inner: Box<dyn ApiClient>,
    effort: ReasoningEffort,
}

impl EffortClient {
    /// Wrap `inner` so every request carries `effort`.
    #[must_use]
    pub fn new(inner: Box<dyn ApiClient>, effort: ReasoningEffort) -> Self {
        Self { inner, effort }
    }

    /// The effort this client stamps onto requests.
    #[must_use]
    pub const fn effort(&self) -> ReasoningEffort {
        self.effort
    }

    /// The context handed to the inner client.
    fn context_with_effort(&self, mut context: RequestContext) -> RequestContext {
        if context.reasoning_effort().is_none() {
            context.set_reasoning_effort(self.effort);
        }
        context
    }
}

impl Clone for EffortClient {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone_box(),
            effort: self.effort,
        }
    }
}

impl std::fmt::Debug for EffortClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffortClient")
            .field("effort", &self.effort)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl ApiClient for EffortClient {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(self.clone())
    }

    fn with_request_context(&self, context: RequestContext) -> Box<dyn ApiClient> {
        Box::new(Self {
            inner: self
                .inner
                .with_request_context(self.context_with_effort(context)),
            effort: self.effort,
        })
    }

    /// Whatever the wrapped client can carry: this one only stamps effort.
    fn supports_server_tools(&self) -> bool {
        self.inner.supports_server_tools()
    }

    async fn create_message(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        self.inner
            .create_message(system, messages, model, max_tokens, tools)
            .await
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        self.inner
            .create_message_streaming(system, messages, model, max_tokens, tools)
            .await
    }
}

/// An [`ApiClient`] that meters every request it carries into the run's cost
/// tracker.
///
/// The turn's main path records usage itself; the auxiliary LLM calls — the
/// compaction summary, the background summary prefetch, the session memory,
/// the tool-use summary — had no accounting at all (the audit's P2-4), which
/// undercounted `/cost`, telemetry and the dollar-ceiling enforcement by
/// however much those calls spend. Wrapping the client those calls go through
/// is the single usage entry the audit asked for: `create_message` records
/// the response's usage, and the streaming wrapper records the usage event as
/// it passes through, so what a stream already reported is not lost.
pub struct MeteredClient {
    inner: Box<dyn ApiClient>,
    cost: crate::cost::SharedCostTracker,
}

impl MeteredClient {
    /// Wrap `inner` so every response's usage is recorded into `cost`.
    #[must_use]
    pub fn new(inner: Box<dyn ApiClient>, cost: crate::cost::SharedCostTracker) -> Self {
        Self { inner, cost }
    }
}

impl Clone for MeteredClient {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone_box(),
            cost: self.cost.clone(),
        }
    }
}

impl std::fmt::Debug for MeteredClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeteredClient").finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl ApiClient for MeteredClient {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(self.clone())
    }

    fn with_request_context(&self, context: RequestContext) -> Box<dyn ApiClient> {
        Box::new(Self {
            inner: self.inner.with_request_context(context),
            cost: self.cost.clone(),
        })
    }

    /// Whatever the wrapped client can carry: this one only meters.
    fn supports_server_tools(&self) -> bool {
        self.inner.supports_server_tools()
    }

    async fn create_message(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        let response = self
            .inner
            .create_message(system, messages, model, max_tokens, tools)
            .await?;
        self.cost.record_usage(&response.usage, model);
        Ok(response)
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        use futures::StreamExt;
        let cost = self.cost.clone();
        let model = model.clone();
        let stream = self
            .inner
            .create_message_streaming(system, messages, &model, max_tokens, tools)
            .await;
        Box::pin(stream.map(move |event| {
            if let StreamEvent::UsageSummary(usage) = &event {
                cost.record_usage(usage, &model);
            }
            event
        }))
    }
}

/// Anthropic API client implementation.
///
/// Supports:
/// - API key authentication via `x-api-key` header
/// - Anthropic version header
/// - Exponential backoff retry for transient failures
/// - Model routing based on `ModelId`
#[derive(Debug, Clone)]
pub struct AnthropicApiClient {
    config: ApiConfig,
    client: Client,
    /// Client used only for streaming requests.
    ///
    /// A whole-request timeout on a streaming response ends the answer while
    /// it is still arriving: the timer covers the body, not just the request
    /// line, so a turn that takes longer than the deadline is cut off
    /// mid-stream. A reasoning model on a hard step can legitimately think for
    /// minutes before its first token, which is not a stalled connection.
    ///
    /// This client bounds the *gap* instead: it fails when no bytes arrive for
    /// `request_timeout_secs`, and lets a long answer take as long as it needs.
    /// The caller's own budget still bounds the whole turn.
    stream_client: Client,
}

impl AnthropicApiClient {
    /// Create a new Anthropic API client with a dedicated `reqwest::Client`.
    ///
    /// Uses the timeout from `config.request_timeout_secs`. The `reqwest::Client`
    /// is the connection pool, and it is shared by every clone: an engine
    /// built from this one by [`Self::cloned_with_request_context`] — which is
    /// what a subagent gets — reuses the connections rather than opening a new
    /// pool. A second constructor taking a caller-supplied client existed for
    /// that pooling and had no callers, because cloning already provides it.
    #[must_use]
    pub fn new(config: ApiConfig) -> Self {
        let deadline = Duration::from_secs(config.request_timeout_secs);
        let (client, stream_client) = if config.request_timeout_secs > 0 {
            (
                Client::builder()
                    .timeout(deadline)
                    .build()
                    .unwrap_or_else(|_| Client::new()),
                Client::builder()
                    .read_timeout(deadline)
                    .build()
                    .unwrap_or_else(|_| Client::new()),
            )
        } else {
            (Client::new(), Client::new())
        };
        Self {
            config,
            client,
            stream_client,
        }
    }

    /// Clone this client with per-request context.
    #[must_use]
    pub fn cloned_with_request_context(&self, context: RequestContext) -> Self {
        let mut cloned = self.clone();
        cloned.config.request_context = Some(context);
        cloned
    }

    /// Resolve the model string from a ModelId.
    fn resolve_model(model: &ModelId) -> &str {
        &model.0
    }

    /// Returns true if this is the official Anthropic API.
    fn is_anthropic_api(&self) -> bool {
        let url = self
            .config
            .base_url
            .strip_suffix('/')
            .unwrap_or(&self.config.base_url);
        url == "https://api.anthropic.com"
    }

    fn user_agent() -> String {
        format!(
            "Codape/{} ({}; {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    }

    /// Cloud providers whose streaming endpoint is not Server-Sent Events.
    ///
    /// Bedrock and Mantle answer `/invoke-with-response-stream` with the AWS
    /// binary event-stream framing; the SSE parser read it line by line and
    /// produced an empty answer reported as a clean `end_turn`. Until a
    /// frame decoder exists, these providers run on the non-streaming
    /// endpoint, whose JSON the blocking parser understands.
    #[must_use]
    const fn cloud_lacks_sse_streaming(kind: crate::providers::cloud::ProviderKind) -> bool {
        matches!(
            kind,
            crate::providers::cloud::ProviderKind::Bedrock
                | crate::providers::cloud::ProviderKind::Mantle
        )
    }

    /// The URL a request goes to.
    ///
    /// A cloud provider puts the model in a path of its own — Bedrock names it
    /// in the path, Vertex names the project, region, and model — so the URL
    /// is built from the provider's shape rather than appended to a base.
    fn request_url(&self, model_name: &str, streaming: bool) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        let Some(cloud) = &self.config.cloud else {
            return format!("{base}/v1/messages");
        };

        let shape = crate::providers::cloud::RequestShape::for_provider(cloud.kind);
        let shape = if streaming && !Self::cloud_lacks_sse_streaming(cloud.kind) {
            shape.streaming(cloud.kind)
        } else {
            shape
        };
        format!(
            "{base}{}",
            shape.render_path(model_name, &cloud.project, &cloud.region)
        )
    }

    /// Add what the provider needs to the request body.
    fn shape_body(&self, body: &mut serde_json::Value, model_name: &str) {
        let Some(cloud) = &self.config.cloud else {
            return;
        };
        let shape = crate::providers::cloud::RequestShape::for_provider(cloud.kind);
        shape.apply_to_body(body);

        if shape.model_in_path
            && let Some(object) = body.as_object_mut()
        {
            // The model is in the path now; Bedrock rejects a body that
            // names it as well.
            object.remove("model");
        }
        let _ = model_name;
    }

    /// How this endpoint can express a reasoning effort.
    ///
    /// A cloud deployment is its own case: Bedrock, Vertex, and the other cloud
    /// kinds all speak the Anthropic Messages shape here, so they take the
    /// extended-thinking budget even though their host name resolves to a
    /// profile Codape does not otherwise know.
    fn reasoning_effort_support(&self) -> ReasoningEffortSupport {
        if self.config.cloud.is_some() {
            return ReasoningEffortSupport::AnthropicThinking;
        }
        self.resolved_profile().reasoning_effort_support()
    }

    /// Apply a reasoning effort to the request body, when this endpoint has an
    /// equivalent for it.
    ///
    /// Anthropic-style endpoints express effort as thinking, and *how* they
    /// express it depends on the model: 4.7 and later reject
    /// `budget_tokens` with a 400 and take `{"type":"adaptive"}` plus a
    /// top-level `output_config.effort`; 4.6 accepts both but deprecates the
    /// budget; 4.5 and earlier reject `adaptive`. The choice is made by
    /// [`ModelId::thinking_encoding`] rather than by guessing from the
    /// provider, because the wrong one is a hard error, not a degradation.
    ///
    /// On the budget encoding, Anthropic rejects a body whose `max_tokens` is
    /// not above that budget, so the ceiling is raised when the caller's is
    /// too low. The adaptive encoding has no budget, so the ceiling is left
    /// alone. An endpoint with no equivalent is left untouched and a warning
    /// says so — the request is not silently reshaped.
    fn apply_reasoning_effort(
        &self,
        body: &mut serde_json::Value,
        model: &ModelId,
        max_tokens: u32,
    ) {
        let Some(effort) = self.config.effective_reasoning_effort() else {
            // No effort of the session's own: still give the request a
            // thinking budget, so a thinking model cannot spend the whole
            // output ceiling reasoning and never act. Only the budget
            // encoding can carry one — the adaptive encoding has no budget
            // field, and an endpoint without an equivalent is left untouched.
            if self.reasoning_effort_support() != ReasoningEffortSupport::AnthropicThinking
                || model.thinking_encoding() != ThinkingEncoding::BudgetTokens
            {
                return;
            }
            let Some(object) = body.as_object_mut() else {
                return;
            };
            let mut budget = DEFAULT_THINKING_BUDGET_TOKENS;
            if let Some(cap) = crate::types::table_max_output_tokens(&model.0) {
                budget = budget.min(cap.saturating_sub(1024).max(1024));
            }
            object.insert(
                "thinking".into(),
                serde_json::json!({"type": "enabled", "budget_tokens": budget}),
            );
            if max_tokens <= budget {
                object.insert("max_tokens".into(), serde_json::json!(budget + 1024));
            }
            return;
        };
        match self.reasoning_effort_support() {
            ReasoningEffortSupport::AnthropicThinking => {
                let Some(object) = body.as_object_mut() else {
                    return;
                };
                // A level this model does not have is a 400, so the request
                // steps down to the highest level it does have instead of
                // failing the turn. `low`..=`high` are accepted by every model
                // that supports effort, so this only ever trims `xhigh`/`max`.
                let requested = effort;
                let effort = supported_effort(model, effort).unwrap_or(effort);
                if effort != requested {
                    tracing::debug!(
                        model = %model.0,
                        requested = %requested,
                        applied = %effort,
                        "model has no such effort level; stepped down"
                    );
                }
                match model.thinking_encoding() {
                    ThinkingEncoding::Adaptive => {
                        object.insert("thinking".into(), serde_json::json!({"type": "adaptive"}));
                        object.insert(
                            "output_config".into(),
                            serde_json::json!({"effort": effort.as_str()}),
                        );
                    }
                    ThinkingEncoding::BudgetTokens => {
                        // A thinking budget is spent out of the same
                        // `max_tokens` ceiling, so the request has to carry at
                        // least the budget. On a model whose output cap is
                        // *below* the budget (Haiku 4.5 caps at 64k while
                        // `effort=max` asks for 65 536) raising `max_tokens`
                        // to clear the budget would instead push it past the
                        // cap, and the provider rejects the whole request. The
                        // budget is trimmed to the room that actually exists.
                        let mut budget = effort.anthropic_thinking_budget();
                        if let Some(cap) = crate::types::table_max_output_tokens(&model.0) {
                            budget = budget.min(cap.saturating_sub(1024).max(1024));
                        }
                        object.insert(
                            "thinking".into(),
                            serde_json::json!({"type": "enabled", "budget_tokens": budget}),
                        );
                        if max_tokens <= budget {
                            object.insert("max_tokens".into(), serde_json::json!(budget + 1024));
                        }
                    }
                }
            }
            ReasoningEffortSupport::OpenAiReasoningEffort | ReasoningEffortSupport::Unsupported => {
                tracing::warn!(
                    provider = self.profile_name(),
                    effort = %effort,
                    "provider has no reasoning-effort control; the request omits it"
                );
            }
        }
    }

    /// Apply the endpoint's authentication to a request.
    ///
    /// The body is passed in because a signature covers it.
    fn apply_auth(
        &self,
        req: reqwest::RequestBuilder,
        url: &str,
        body: &[u8],
        request_id: &str,
    ) -> reqwest::RequestBuilder {
        use crate::providers::cloud::{AuthStyle, AwsCredentials, sign_v4, signing_service};

        let Some(cloud) = &self.config.cloud else {
            return if self.is_anthropic_api() {
                req.header("x-api-key", &self.config.api_key)
                    .header("anthropic-version", "2023-06-01")
            } else {
                req.header("Authorization", format!("Bearer {}", self.config.api_key))
            };
        };

        let shape = crate::providers::cloud::RequestShape::for_provider(cloud.kind);

        // Headers the provider asks for by name; an empty value means unset.
        let mut req = req;
        for name in shape.extra_headers.keys() {
            let value = header_value(name);
            if !value.is_empty() {
                req = req.header(name.as_str(), value);
            }
        }

        match cloud.kind.auth() {
            AuthStyle::AwsSigV4 => {
                match AwsCredentials::from_env() {
                    Some(credentials) => {
                        let (host, path, query) = split_url(url);
                        let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
                        let signed = sign_v4(
                            &credentials,
                            "POST",
                            &host,
                            &path,
                            &query,
                            body,
                            &cloud.region,
                            signing_service(cloud.kind),
                            &timestamp,
                        );
                        tracing::debug!(
                            provider = cloud.kind.name(),
                            request_id = %request_id,
                            "signed request with sigv4"
                        );
                        req.header("x-amz-date", signed.amz_date)
                            .header("Authorization", signed.authorization)
                    }
                    // Bedrock and Mantle take a bearer token instead, which is
                    // what makes them usable without an AWS SDK.
                    None if cloud.kind.accepts_bearer() => {
                        req.header("Authorization", format!("Bearer {}", self.config.api_key))
                    }
                    None => req.header("Authorization", format!("Bearer {}", self.config.api_key)),
                }
            }
            AuthStyle::AzureApiKey => req.header("api-key", &self.config.api_key),
            AuthStyle::GoogleAccessToken | AuthStyle::Bearer => {
                req.header("Authorization", format!("Bearer {}", self.config.api_key))
            }
            AuthStyle::AnthropicApiKey => req.header("x-api-key", &self.config.api_key),
        }
    }

    /// Attach cache breakpoints when the client is configured to.
    fn maybe_apply_cache_breakpoints(&self, body: &mut serde_json::Value) {
        if self.config.prompt_caching {
            apply_cache_breakpoints(body);
        }
    }

    pub(crate) fn resolved_profile(&self) -> ResolvedProviderProfile {
        ResolvedProviderProfile::resolve(
            self.config.provider_profile.as_deref(),
            &self.config.base_url,
            ProviderApiStyle::AnthropicMessages,
        )
    }

    fn profile_name(&self) -> &'static str {
        self.resolved_profile().name
    }

    fn log_request_start(
        &self,
        request_id: &str,
        model_name: &str,
        streaming: bool,
        tool_count: usize,
        tool_fallback: bool,
    ) {
        tracing::info!(
            provider = "anthropic",
            profile = self.profile_name(),
            request_id = %request_id,
            model = model_name,
            base_url = %self.config.base_url,
            streaming,
            tool_count,
            tool_fallback,
            metadata_policy = ?self.config.metadata_policy,
            "provider request started"
        );
    }

    fn log_response(
        &self,
        request_id: &str,
        status: u16,
        server_request_id: Option<&str>,
        tool_fallback: bool,
    ) {
        tracing::info!(
            provider = "anthropic",
            profile = self.profile_name(),
            request_id = %request_id,
            status,
            server_request_id = server_request_id.unwrap_or(""),
            tool_fallback,
            "provider response received"
        );
    }

    fn format_error_message(
        request_id: &str,
        server_request_id: Option<&str>,
        message: &str,
        fallback_reason: Option<&str>,
    ) -> String {
        use std::fmt::Write as _;

        let mut diagnostics = format!("request_id={request_id}");
        if let Some(server_request_id) = server_request_id.filter(|id| !id.is_empty()) {
            let _ = write!(diagnostics, ", server_request_id={server_request_id}");
        }
        if let Some(fallback_reason) = fallback_reason {
            let _ = write!(diagnostics, ", fallback_reason={fallback_reason}");
        }
        format!("{message} [{diagnostics}]")
    }

    fn build_metadata_user_id(&self, request_id: &str) -> String {
        let session_id = self
            .config
            .request_context
            .as_ref()
            .and_then(|ctx| ctx.session_id.clone())
            .or_else(|| self.config.session_id.clone())
            .or_else(|| std::env::var("CODAPE_SESSION_ID").ok())
            .unwrap_or_else(|| "unknown".into());
        let device_id = self
            .config
            .request_context
            .as_ref()
            .and_then(|ctx| ctx.device_id.clone())
            .or_else(|| self.config.device_id.clone())
            .or_else(|| std::env::var("CODAPE_DEVICE_ID").ok())
            .unwrap_or_else(|| "unknown".into());
        serde_json::json!({
            "device_id": device_id,
            "session_id": session_id,
            "turn_id": self.config.request_context.as_ref().and_then(|ctx| ctx.turn_id.clone()).unwrap_or_else(|| "unknown".into()),
            "agent_id": self.config.request_context.as_ref().and_then(|ctx| ctx.agent_id.clone()).unwrap_or_else(|| "main".into()),
            "client": self.config.client_name,
            "request_id": request_id,
        })
        .to_string()
    }

    fn apply_standard_headers(
        &self,
        mut req: reqwest::RequestBuilder,
        request_id: &str,
    ) -> reqwest::RequestBuilder {
        let user_agent = Self::user_agent();
        req = req
            .header("User-Agent", user_agent.clone())
            .header("X-Codape-Client", &self.config.client_name)
            .header("X-Codape-Request-Id", request_id);

        if let Some(session_id) = self
            .config
            .request_context
            .as_ref()
            .and_then(|ctx| ctx.session_id.clone())
            .or_else(|| self.config.session_id.clone())
            .or_else(|| std::env::var("CODAPE_SESSION_ID").ok())
            && !session_id.trim().is_empty()
        {
            req = req.header("X-Codape-Session-Id", session_id);
        }

        if let Some(agent_id) = self
            .config
            .request_context
            .as_ref()
            .and_then(|ctx| ctx.agent_id.clone())
            && !agent_id.trim().is_empty()
        {
            req = req.header("X-Codape-Agent-Id", agent_id);
        }

        if self.profile_name() == "dashscope" {
            req = req
                .header("X-DashScope-UserAgent", user_agent)
                .header("X-DashScope-CacheControl", "enable")
                .header(
                    "X-DashScope-AuthType",
                    std::env::var("CODAPE_AUTHTYPE").unwrap_or_else(|_| "api_key".into()),
                );
        }

        for (k, v) in &self.config.custom_headers {
            req = req.header(k, v);
        }

        req
    }

    fn attach_metadata(&self, body: &mut serde_json::Value, request_id: &str) {
        if self.config.metadata_policy == MetadataPolicy::None {
            return;
        }
        if let Some(obj) = body.as_object_mut() {
            if obj.contains_key("metadata") {
                return;
            }
            let session_context = serde_json::json!({
                "session_id": self.config.request_context.as_ref().and_then(|ctx| ctx.session_id.clone()).or_else(|| self.config.session_id.clone()).unwrap_or_else(|| "unknown".into()),
                "turn_id": self.config.request_context.as_ref().and_then(|ctx| ctx.turn_id.clone()).unwrap_or_else(|| "unknown".into()),
                "agent_id": self.config.request_context.as_ref().and_then(|ctx| ctx.agent_id.clone()).unwrap_or_else(|| "main".into()),
            });
            obj.insert(
                "metadata".to_string(),
                serde_json::json!({
                    "user_id": self.build_metadata_user_id(request_id),
                    "session_context": session_context,
                }),
            );
        }
    }

    /// Execute a request with retry logic.
    async fn with_retry<F, Fut, T>(&self, operation: F) -> Result<T, ApiError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, ApiError>>,
    {
        let mut last_error: Option<ApiError> = None;
        for attempt in 0..=self.config.max_retries {
            if attempt > 0 {
                // The backoff follows the classification: a rate limit backs
                // off further than a dropped connection.
                let previous = last_error.as_ref().map_or(
                    ErrorTriage {
                        class: ErrorClass::Unknown,
                        action: RetryAction::Retry,
                    },
                    triage,
                );
                let backoff = retry_backoff_for(attempt, self.config.retry_backoff, &previous);
                tracing::debug!(
                    "API retry {attempt}/{} after {} — backing off {backoff:?}",
                    self.config.max_retries,
                    previous.class
                );
                sleep(backoff).await;
            }

            match operation().await {
                Ok(value) => return Ok(value),
                Err(e) => {
                    if is_retryable(&e) {
                        last_error = Some(e);
                    } else {
                        return Err(e);
                    }
                }
            }
        }

        Err(ApiError::RetryExhausted {
            attempts: self.config.max_retries + 1,
            last_error_message: last_error.map_or_else(|| "unknown".into(), |e| e.to_string()),
        })
    }
}

#[async_trait::async_trait]
impl ApiClient for AnthropicApiClient {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            config: self.config.clone(),
            client: self.client.clone(),
            stream_client: self.stream_client.clone(),
        })
    }

    fn with_request_context(&self, context: RequestContext) -> Box<dyn ApiClient> {
        Box::new(self.cloned_with_request_context(context))
    }

    /// Only Anthropic's own endpoint.
    ///
    /// The versioned server-tool types are Anthropic's, and support for them
    /// varies by deployment: on Vertex only the older `web_search_20250305`
    /// exists and web fetch is absent, and a gateway that answers the same
    /// JSON may accept the declaration and never run the tool. Declaring one
    /// where it is not run turns a session that searched into one that
    /// silently stopped, so the declaration goes only where it is known to
    /// work — and the flag that asked for it says so when it is elsewhere.
    fn supports_server_tools(&self) -> bool {
        self.config.cloud.is_none() && self.is_anthropic_api()
    }

    async fn create_message(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        if self.config.api_key.is_empty() {
            return Err(ApiError::Auth(
                "ANTHROPIC_API_KEY environment variable is not set".into(),
            ));
        }

        let model_name = Self::resolve_model(model);
        let url = self.request_url(model_name, false);
        let request_id = Uuid::new_v4().to_string();

        let mut body = serde_json::json!({
            "model": model_name,
            "system": system,
            "messages": messages,
            "max_tokens": max_tokens,
        });
        self.attach_metadata(&mut body, &request_id);
        self.shape_body(&mut body, model_name);
        self.apply_reasoning_effort(&mut body, model, max_tokens);

        let capabilities = self.resolved_profile().capabilities;
        let tool_fallback = !tools.is_empty() && !capabilities.tool_use;
        self.log_request_start(
            &request_id,
            model_name,
            false,
            if capabilities.tool_use {
                tools.len()
            } else {
                0
            },
            tool_fallback,
        );

        if !tools.is_empty() && capabilities.tool_use {
            // Each tool declares itself: a client tool carries its schema,
            // a provider-run tool carries the versioned type the provider
            // dispatches on.
            let tools_json: Vec<serde_json::Value> =
                tools.iter().map(ToolInfo::request_declaration).collect();
            body.as_object_mut()
                .unwrap()
                .insert("tools".to_string(), serde_json::Value::Array(tools_json));
        }

        self.maybe_apply_cache_breakpoints(&mut body);

        // The bytes are serialized here rather than by `json()`, because a
        // signed request has to hash exactly what it sends.
        let body_bytes = serde_json::to_vec(&body)
            .map_err(|e| ApiError::Http(format!("could not serialize the request: {e}")))?;

        let response = self
            .with_retry(|| async {
                let mut req = self
                    .client
                    .post(&url)
                    .header("content-type", "application/json")
                    // Anthropic-compatible gateways (Qwen/Kimi/etc.) may expect this
                    // version header even when the host is not api.anthropic.com.
                    .header("anthropic-version", "2023-06-01");
                req = self.apply_standard_headers(req, &request_id);
                req = self.apply_auth(req, &url, &body_bytes, &request_id);

                let resp = req
                    .body(body_bytes.clone())
                    .send()
                    .await
                    .map_err(ApiError::from)?;

                let status = resp.status().as_u16();
                let server_request_id = resp
                    .headers()
                    .get("x-request-id")
                    .or_else(|| resp.headers().get("request-id"))
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                if status >= 400 {
                    let body = resp.text().await.unwrap_or_default();
                    let err_text = Self::format_error_message(
                        &request_id,
                        server_request_id.as_deref(),
                        &body,
                        None,
                    );
                    if err_text.to_ascii_lowercase().contains("coding agent")
                        || err_text.to_ascii_lowercase().contains("access policy")
                    {
                        return Err(ApiError::AccessPolicy(err_text));
                    }
                    return Err(ApiError::Response {
                        status,
                        message: err_text,
                    });
                }

                let json: serde_json::Value = resp.json().await.map_err(ApiError::from)?;
                Ok(parse_anthropic_json(&json))
            })
            .await?;

        self.log_response(&request_id, 200, None, tool_fallback);

        Ok(response)
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        if self.config.api_key.is_empty() {
            return Box::pin(futures::stream::once(async {
                StreamEvent::Error(ApiError::Auth(
                    "ANTHROPIC_API_KEY environment variable is not set".into(),
                ))
            }));
        }

        let model_name = Self::resolve_model(model).to_string();
        // Bedrock and Mantle stream over the AWS event-stream framing, which
        // the SSE parser cannot read — its answer arrived as an empty, clean
        // "end_turn". Until a frame decoder exists, these run the
        // non-streaming endpoint and the JSON response is converted to the
        // same events; the engine's view does not change.
        let lacks_sse = self
            .config
            .cloud
            .as_ref()
            .is_some_and(|cloud| Self::cloud_lacks_sse_streaming(cloud.kind));
        let url = self.request_url(&model_name, true);
        let request_id = Uuid::new_v4().to_string();
        let mut body = serde_json::json!({
            "model": model_name.clone(),
            "system": system,
            "messages": messages,
            "max_tokens": max_tokens,
            "stream": !lacks_sse,
        });
        self.attach_metadata(&mut body, &request_id);
        self.shape_body(&mut body, &model_name);
        self.apply_reasoning_effort(&mut body, model, max_tokens);

        let capabilities = self.resolved_profile().capabilities;
        let tool_fallback = !tools.is_empty() && !capabilities.tool_use;
        self.log_request_start(
            &request_id,
            &model_name,
            true,
            if capabilities.tool_use {
                tools.len()
            } else {
                0
            },
            tool_fallback,
        );

        if !tools.is_empty() && capabilities.tool_use {
            // Each tool declares itself: a client tool carries its schema,
            // a provider-run tool carries the versioned type the provider
            // dispatches on.
            let tools_json: Vec<serde_json::Value> =
                tools.iter().map(ToolInfo::request_declaration).collect();
            body.as_object_mut()
                .unwrap()
                .insert("tools".to_string(), serde_json::Value::Array(tools_json));
        }

        self.maybe_apply_cache_breakpoints(&mut body);

        // Streaming uses the client with no whole-request deadline: the
        // answer is still arriving while the timer would be running out.
        let client = self.stream_client.clone();
        let config = self.config.clone();

        Box::pin(
            futures::stream::once(async move {
                let temp_client = Self {
                    config,
                    client: client.clone(),
                    stream_client: client.clone(),
                };
                tracing::debug!(
                    provider = "anthropic",
                    profile = temp_client.profile_name(),
                    request_id = %request_id,
                    body = %serde_json::to_string(&body).unwrap_or_default(),
                    "starting streaming provider request"
                );
                let mut req = client
                    .post(&url)
                    .header("content-type", "application/json")
                    // Anthropic-compatible gateways (Qwen/Kimi/etc.) may expect this
                    // version header even when the host is not api.anthropic.com.
                    .header("anthropic-version", "2023-06-01");
                req = temp_client.apply_standard_headers(req, &request_id);

                let body_bytes = match serde_json::to_vec(&body) {
                    Ok(bytes) => bytes,
                    // This closure returns a stream, so a failure here is an
                    // error event rather than a `Result`.
                    Err(error) => {
                        let message = format!("could not serialize the request: {error}");
                        return futures::stream::once(async move {
                            StreamEvent::Error(ApiError::Http(message))
                        })
                        .chain(futures::stream::once(async move { StreamEvent::StreamEnd }))
                        .boxed();
                    }
                };
                req = temp_client.apply_auth(req, &url, &body_bytes, &request_id);

                let response = req.body(body_bytes).send().await;

                match response {
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        let server_request_id = resp
                            .headers()
                            .get("x-request-id")
                            .or_else(|| resp.headers().get("request-id"))
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        if status >= 400 {
                            let body = resp.text().await.unwrap_or_default();
                            let err_text = Self::format_error_message(
                                &request_id,
                                server_request_id.as_deref(),
                                &body,
                                None,
                            );
                            if err_text.to_ascii_lowercase().contains("coding agent")
                                || err_text.to_ascii_lowercase().contains("access policy")
                            {
                                return futures::stream::once(async move {
                                    StreamEvent::Error(ApiError::AccessPolicy(err_text))
                                })
                                .chain(futures::stream::once(async move { StreamEvent::StreamEnd }))
                                .boxed();
                            }
                            return futures::stream::once(async move {
                                StreamEvent::Error(ApiError::Response {
                                    status,
                                    message: err_text,
                                })
                            })
                            .chain(futures::stream::once(async move { StreamEvent::StreamEnd }))
                            .boxed();
                        }

                        tracing::info!(
                            provider = "anthropic",
                            profile = temp_client.profile_name(),
                            request_id = %request_id,
                            status,
                            server_request_id = server_request_id.as_deref().unwrap_or(""),
                            tool_fallback,
                            "streaming provider response started"
                        );

                        let kind = temp_client
                            .config
                            .cloud
                            .as_ref()
                            .map_or(crate::providers::cloud::ProviderKind::FirstParty, |c| {
                                c.kind
                            });
                        if Self::cloud_lacks_sse_streaming(kind) {
                            // The event-stream framing carries the same
                            // Anthropic event JSON the SSE stream does, one
                            // object per binary frame; the same decoder that
                            // turns SSE payloads into events decodes these.
                            // The request body said `"stream": true`, so the
                            // endpoint is the streaming one.
                            let byte_stream = resp.bytes_stream();
                            let decoder = crate::eventstream::AwsEventStreamDecoder::default();
                            let state = SseParserState::default();
                            return futures::stream::unfold(
                                (byte_stream, decoder, state, std::collections::VecDeque::new(), false),
                                |(byte_stream, decoder, state, mut pending, mut done)| async move {
                                    let (mut byte_stream, mut decoder, mut state) =
                                        (byte_stream, decoder, state);
                                    loop {
                                        if let Some(event) = pending.pop_front() {
                                            return Some((event, (byte_stream, decoder, state, pending, done)));
                                        }
                                        if done {
                                            return None;
                                        }
                                        match futures::StreamExt::next(&mut byte_stream).await {
                                            Some(Ok(chunk)) => {
                                                match decoder.feed(&chunk) {
                                                    Ok(frames) => {
                                                        for frame in frames {
                                                            match frame.message_type.as_str() {
                                                                "event" => {
                                                                    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&frame.payload) {
                                                                        pending.extend(parse_stream_event(&value, &mut state));
                                                                    }
                                                                }
                                                                "exception" => {
                                                                    let payload = String::from_utf8_lossy(&frame.payload);
                                                                    pending.push_back(StreamEvent::Error(ApiError::Http(
                                                                        format!("the provider reported an exception frame: {payload}"),
                                                                    )));
                                                                }
                                                                _ => {}
                                                            }
                                                        }
                                                    }
                                                    Err(error) => {
                                                        pending.push_back(StreamEvent::Error(ApiError::Http(
                                                            error.to_string(),
                                                        )));
                                                        pending.push_back(StreamEvent::StreamEnd);
                                                        done = true;
                                                    }
                                                }
                                            }
                                            Some(Err(error)) => {
                                                pending.push_back(StreamEvent::Error(ApiError::from(error)));
                                                pending.push_back(StreamEvent::StreamEnd);
                                                done = true;
                                            }
                                            None => {
                                                // The body ended. A message that
                                                // never closed was cut off mid-answer
                                                // — the same report the SSE path makes.
                                                if state.message_opened && !state.message_closed {
                                                    pending.push_back(StreamEvent::Error(
                                                        ApiError::Http(
                                                            "the event stream ended without message_stop"
                                                                .into(),
                                                        ),
                                                    ));
                                                }
                                                pending.push_back(StreamEvent::StreamEnd);
                                                done = true;
                                            }
                                        }
                                    }
                                },
                            )
                            .boxed();
                        }

                        parse_sse_stream(resp.bytes_stream()).boxed()
                    }
                    Err(e) => {
                        futures::stream::once(async move { StreamEvent::Error(ApiError::from(e)) })
                            .chain(futures::stream::once(async move { StreamEvent::StreamEnd }))
                            .boxed()
                    }
                }
            })
            .flatten(),
        )
    }
}

/// Parse an SSE byte stream into `StreamEvent`s.
///
/// Anthropic SSE format:
/// ```text
/// event: message_start
/// data: {"type":"message_start","message":{...}}
///
/// event: content_block_delta
/// data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"..."}}
///
/// event: message_delta
/// data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{...}}
///
/// event: message_stop
/// data: {"type":"message_stop"}
/// ```
/// State carried across SSE message parses to track content block indices.
#[derive(Debug, Default)]
struct SseParserState {
    /// Maps content block index -> tool_call_id for tool_use blocks.
    index_to_id: std::collections::HashMap<usize, String>,
    /// Whether `message_start` has been seen. A body that ends with an open
    /// message and no `message_stop` was cut off mid-answer, which is a
    /// retryable failure — not a normal end the engine may report as a
    /// completed turn.
    message_opened: bool,
    /// Whether `message_stop` has been seen.
    message_closed: bool,
    /// Input-JSON deltas that arrived before their `content_block_start`.
    /// Buffered and flushed once the mapping is known.
    deferred_deltas: Vec<(usize, String)>,
    /// Usage reported by `message_start`, held until a later event spends it.
    ///
    /// `message_start` opens the message and reports the request's input
    /// tokens; `message_delta` closes it with the output tokens. Only the
    /// second is where a billable request becomes final, so the first is kept
    /// here rather than emitted — a `message_start` on its own is a request
    /// that has not been billed yet.
    ///
    /// It has to be kept at all because `message_delta` is not obliged to
    /// repeat the input side: the API's `MessageDeltaUsage.input_tokens` is
    /// optional, while `Usage.input_tokens` on the start event is required. A
    /// provider that sends only `output_tokens` there is conforming, and
    /// reading usage from the delta alone billed every such request as zero
    /// input tokens.
    start_usage: Option<UsageSummary>,
    /// Whether `message_delta` already spoke for this message, so the held
    /// `message_start` usage is not attached to a second one.
    start_usage_spent: bool,
}

/// Whether a content-block type belongs to a tool the provider ran itself.
///
/// `server_tool_use` is the provider saying it is about to run one of its
/// tools; every `*_tool_result` is that tool's answer (`web_search_tool_result`,
/// `web_fetch_tool_result`, `code_execution_tool_result`, the code-execution
/// variants, and any result type a future version adds). A plain `tool_result`
/// is the *client's* answer to a local call and must keep its existing path,
/// which is why the suffix test excludes it.
#[must_use]
fn is_server_block_type(block_type: &str) -> bool {
    block_type == "server_tool_use"
        || (block_type.ends_with("_tool_result") && block_type != "tool_result")
}

/// The value of a provider header, read from the environment.
///
/// The one that matters is Bedrock's service tier, which is how a deployment
/// asks for a capacity tier; unset means the provider's default.
fn header_value(name: &str) -> String {
    match name {
        "X-Amzn-Bedrock-Service-Tier" => {
            std::env::var("ANTHROPIC_BEDROCK_SERVICE_TIER").unwrap_or_default()
        }
        other => {
            let key = format!("ANTHROPIC_{}", other.replace('-', "_").to_ascii_uppercase());
            std::env::var(key).unwrap_or_default()
        }
    }
}

/// Split a URL into the host, path, and query a signature needs.
fn split_url(url: &str) -> (String, String, String) {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);

    let (authority, rest) = without_scheme
        .find('/')
        .map_or((without_scheme, ""), |index| {
            (&without_scheme[..index], &without_scheme[index..])
        });

    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (
            if rest.is_empty() {
                "/".to_string()
            } else {
                rest.to_string()
            },
            String::new(),
        ),
    };

    let host = authority.rsplit('@').next().unwrap_or(authority);
    (host.to_string(), path, query)
}

/// The marker that asks the Anthropic API to cache a prefix.
fn cache_control() -> serde_json::Value {
    serde_json::json!({"type": "ephemeral"})
}

/// Attach ephemeral `cache_control` breakpoints to an Anthropic Messages body.
///
/// The Anthropic API caches a request prefix only at a marked breakpoint, and
/// accepts at most four per request. The markers go on, in prefix order:
///
/// 1. the last `system` block (converting the string form to a text block,
///    which is what makes a marker attachable);
/// 2. the last tool definition;
/// 3. the last content block of the last message;
/// 4. the last content block of the second-to-last message, when there is one.
///
/// The last two are a sliding pair: the next request reads the prefix this one
/// just wrote, while the older breakpoint stays a valid read point.
///
/// Empty prefixes are never marked, and the four-breakpoint cap is enforced by
/// construction. Only the Anthropic protocol client calls this — OpenAI-shaped
/// providers reject `cache_control` and cache automatically.
fn apply_cache_breakpoints(body: &mut serde_json::Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    let mut breakpoints = 0_usize;

    if let Some(system) = object.get_mut("system") {
        match system {
            serde_json::Value::String(text) if !text.trim().is_empty() => {
                let mut blocks = system_blocks(&std::mem::take(text));
                if mark_stable_system_block(&mut blocks) {
                    *system = serde_json::Value::Array(blocks);
                    breakpoints += 1;
                }
            }
            serde_json::Value::Array(blocks) => {
                split_trailing_system_context(blocks);
                if mark_stable_system_block(blocks) {
                    breakpoints += 1;
                }
            }
            _ => {}
        }
    }

    if let Some(serde_json::Value::Array(tools)) = object.get_mut("tools")
        && mark_last_block(tools)
    {
        breakpoints += 1;
    }

    if let Some(serde_json::Value::Array(messages)) = object.get_mut("messages") {
        if breakpoints < 4
            && let Some(last) = messages.last_mut()
            && mark_message(last)
        {
            breakpoints += 1;
        }
        let message_count = messages.len();
        if breakpoints < 4
            && message_count >= 2
            && let Some(second_to_last) = messages.get_mut(message_count - 2)
        {
            let _ = mark_message(second_to_last);
        }
    }
}

/// Split a system string at the working-tree snapshot, when it has one.
///
/// The separator newlines ahead of the heading belong to the `"\n\n"` join the
/// engine uses, not to the stable text, so they are trimmed off the end of the
/// first block rather than carried into the cache hash.
fn system_blocks(system: &str) -> Vec<serde_json::Value> {
    let Some(at) = system.rfind(PromptCompiler::SYSTEM_CONTEXT_MARKER) else {
        return vec![text_block(system)];
    };
    let (stable, snapshot) = system.split_at(at);
    let stable = stable.trim_end();
    if stable.trim().is_empty() {
        // The string is only a snapshot: there is nothing stable to cache.
        return vec![text_block(snapshot)];
    }
    vec![text_block(stable), text_block(snapshot)]
}

/// One `type: "text"` block, with no breakpoint attached.
fn text_block(text: &str) -> serde_json::Value {
    serde_json::json!({"type": "text", "text": text})
}

/// Replace a trailing snapshot block with its own block, if it is still fused.
///
/// A caller that builds the block array itself may have put the snapshot in
/// the same block as the stable text. Splitting it here means the breakpoint
/// is placed correctly regardless of how the array was assembled.
fn split_trailing_system_context(blocks: &mut Vec<serde_json::Value>) {
    let Some(text) = blocks
        .last()
        .and_then(|block| block.get("text"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    let Some(at) = text.rfind(PromptCompiler::SYSTEM_CONTEXT_MARKER) else {
        return;
    };
    let (stable, snapshot) = text.split_at(at);
    let stable = stable.trim_end();
    if stable.trim().is_empty() {
        // The block is only the snapshot: nothing to separate.
        return;
    }
    *blocks.last_mut().expect("just read") = text_block(stable);
    blocks.push(text_block(snapshot));
}

/// Mark the last block that is *not* the working-tree snapshot.
///
/// This is the block the cached prefix ends at. When the snapshot is the only
/// block, it is marked as before: the request has nothing else to cache, and
/// leaving the prefix unmarked would cost more than the occasional miss.
fn mark_stable_system_block(blocks: &mut [serde_json::Value]) -> bool {
    let snapshot_index = blocks
        .iter()
        .position(|block| {
            block
                .get("text")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| {
                    text.trim_start()
                        .starts_with(PromptCompiler::SYSTEM_CONTEXT_MARKER)
                })
        })
        .unwrap_or(blocks.len());
    let index = if snapshot_index == 0 {
        0
    } else {
        snapshot_index.saturating_sub(1)
    };
    let Some(block) = blocks.get_mut(index) else {
        return false;
    };
    if block
        .get("text")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|text| text.trim().is_empty())
    {
        return false;
    }
    let Some(block) = block.as_object_mut() else {
        return false;
    };
    block.insert("cache_control".to_string(), cache_control());
    true
}

/// Mark the last cacheable block of a block array.
///
/// Returns whether a marker was attached. An empty array, a non-object block,
/// or an empty text block is left alone: marking it would cache nothing.
fn mark_last_block(blocks: &mut [serde_json::Value]) -> bool {
    let Some(last) = blocks.last_mut() else {
        return false;
    };
    if last.get("type").and_then(serde_json::Value::as_str) == Some("text")
        && last
            .get("text")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| text.trim().is_empty())
    {
        return false;
    }
    let Some(block) = last.as_object_mut() else {
        return false;
    };
    block.insert("cache_control".to_string(), cache_control());
    true
}

/// Mark the last content block of one message.
///
/// Anthropic accepts message content as a string or an array of blocks; a
/// string is converted to a one-block array so the marker has somewhere to go.
fn mark_message(message: &mut serde_json::Value) -> bool {
    let Some(object) = message.as_object_mut() else {
        return false;
    };
    let Some(content) = object.get_mut("content") else {
        return false;
    };
    match content {
        serde_json::Value::String(text) if !text.trim().is_empty() => {
            let text = std::mem::take(text);
            *content = serde_json::json!([{
                "type": "text",
                "text": text,
                "cache_control": cache_control(),
            }]);
            true
        }
        serde_json::Value::Array(blocks) => mark_last_block(blocks),
        _ => false,
    }
}

/// Parse every complete block left in `buffer`, and the unterminated tail
/// after them.
///
/// A block boundary is a blank line, so a provider that closes the body right
/// after the last event's single newline never produced one. That last block is
/// then still in the buffer when the stream ends — complete, and carrying
/// exactly the events a stream has only once: `message_delta` with the stop
/// reason and the usage. Parsing only up to the last boundary dropped it, and
/// the turn ended with no stop reason and no cost.
fn drain_sse_buffer(buffer: &mut String, state: &mut SseParserState) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    while let Some(pos) = crate::stream_utils::find_sse_message_boundary(buffer) {
        let message = buffer[..pos].to_string();
        buffer.drain(..=pos);
        events.extend(parse_sse_message(&message, state));
    }
    if !buffer.trim().is_empty() {
        let message = std::mem::take(buffer);
        events.extend(parse_sse_message(&message, state));
    }
    events
}

/// Split `events` into the one to yield now and the rest to hand out before
/// the stream is polled again.
fn split_first(events: Vec<StreamEvent>) -> Option<(StreamEvent, Vec<StreamEvent>)> {
    let mut it = events.into_iter();
    let first = it.next()?;
    Some((first, it.collect()))
}

/// Parse an Anthropic-shaped response body into an [`ApiResponse`].
///
/// Shared by the blocking request and the Bedrock/Mantle streaming
/// mitigation, which runs the non-streaming endpoint and converts the
/// complete JSON to stream events — one parser, so the two transports
/// cannot drift.
#[must_use]
pub(crate) fn parse_anthropic_json(json: &serde_json::Value) -> ApiResponse {
    let content_blocks = json["content"].as_array();
    let mut text_parts = Vec::new();
    let mut text_len = 0usize;
    let mut tool_calls = Vec::new();
    let mut thinking = None;
    let mut server_blocks = Vec::new();
    if let Some(blocks) = content_blocks {
        for block in blocks {
            match block.get("type").and_then(|v| v.as_str()) {
                Some("text") => {
                    if let Some(t) = block["text"].as_str() {
                        text_parts.push(t);
                        text_len += t.len();
                    }
                }
                Some("tool_use") => {
                    if let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) {
                        tool_calls.push(ToolCall {
                            id: id.to_string(),
                            name: name.to_string(),
                            input: block["input"].clone(),
                        });
                    }
                }
                Some("thinking") => {
                    // Providers in thinking mode require the block
                    // — including its opaque signature — to be
                    // passed back on the next request.
                    thinking = Some(ThinkingBlock {
                        thinking: block["thinking"].as_str().unwrap_or_default().to_string(),
                        signature: block["signature"].as_str().unwrap_or_default().to_string(),
                    });
                }
                Some(block_type) if is_server_block_type(block_type) => {
                    // The provider ran this one itself. Keep the
                    // block whole — the next request is validated
                    // against exactly the shape that came out —
                    // and remember where in the text it sat.
                    server_blocks.push((text_len, block.clone()));
                }
                _ => {}
            }
        }
    }
    let content = text_parts.join("");

    let stop_reason = json["stop_reason"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();

    #[allow(clippy::cast_possible_truncation)]
    let usage = UsageSummary {
        input_tokens: json["usage"]["input_tokens"].as_u64().unwrap_or(0) as usize,
        output_tokens: json["usage"]["output_tokens"].as_u64().unwrap_or(0) as usize,
        cache_read_tokens: json["usage"]["cache_read_input_tokens"]
            .as_u64()
            .unwrap_or(0) as usize,
        cache_creation_tokens: json["usage"]["cache_creation_input_tokens"]
            .as_u64()
            .unwrap_or(0) as usize,
    };

    ApiResponse {
        content,
        tool_calls,
        usage,
        stop_reason,
        thinking,
        server_blocks,
    }
}

/// Convert a complete response into the stream events the engine consumes.
///
/// Providers whose streaming transport is not SSE (Bedrock and Mantle answer
/// with the AWS event-stream framing) run their non-streaming endpoint and
/// convert here, so the engine's view does not change with the transport.
/// `StopReason` rides after the blocks, mirroring the order a stream emits
/// them in.
#[must_use]
pub fn response_to_stream_events(resp: ApiResponse) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    if let Some(block) = resp.thinking {
        if !block.thinking.is_empty() {
            events.push(StreamEvent::ThinkingDelta(block.thinking));
        }
        if !block.signature.is_empty() {
            events.push(StreamEvent::SignatureDelta(block.signature));
        }
    }
    // Text and provider-run tool blocks go out in the order the provider
    // produced them: a search result precedes the text that cites it, and
    // replaying it afterwards would be a turn the provider never emitted.
    let mut cursor = 0usize;
    for (offset, block) in resp.server_blocks {
        let mut offset = offset.min(resp.content.len());
        while offset > cursor && !resp.content.is_char_boundary(offset) {
            offset -= 1;
        }
        if offset > cursor {
            events.push(StreamEvent::TextDelta(
                resp.content[cursor..offset].to_string(),
            ));
            cursor = offset;
        }
        events.push(StreamEvent::ServerBlock(block));
    }
    if cursor < resp.content.len() {
        events.push(StreamEvent::TextDelta(resp.content[cursor..].to_string()));
    }
    for tc in resp.tool_calls {
        events.push(StreamEvent::ToolCallBlockStart {
            id: tc.id.clone(),
            name: tc.name.clone(),
        });
        events.push(StreamEvent::ToolCallBlockEnd {
            id: tc.id,
            input: tc.input,
        });
    }
    events.push(StreamEvent::UsageSummary(resp.usage));
    events.push(StreamEvent::StopReason(resp.stop_reason));
    events.push(StreamEvent::StreamEnd);
    events
}

fn parse_sse_stream(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
) -> impl futures::Stream<Item = StreamEvent> + Send + 'static {
    use crate::stream_utils::Utf8ChunkDecoder;
    use futures::StreamExt;

    let pinned = Box::pin(stream);

    futures::stream::unfold(
        (
            pinned,
            String::new(),
            SseParserState::default(),
            Utf8ChunkDecoder::new(),
            Vec::<StreamEvent>::new(),
            false,
        ),
        |(mut inner, mut buffer, mut state, mut decoder, mut outbox, finished)| async move {
            loop {
                if let Some(event) = (!outbox.is_empty()).then(|| outbox.remove(0)) {
                    return Some((event, (inner, buffer, state, decoder, outbox, finished)));
                }
                // The body is over and its last block has been handed out.
                // Polling a finished stream again is not something a `Stream`
                // promises to survive.
                if finished {
                    return None;
                }

                if let Some(pos) = crate::stream_utils::find_sse_message_boundary(&buffer) {
                    let message = buffer[..pos].to_string();
                    buffer.drain(..=pos);

                    let parsed = parse_sse_message(&message, &mut state);
                    let mut it = parsed.into_iter();
                    if let Some(first) = it.next() {
                        outbox = it.collect();
                        return Some((first, (inner, buffer, state, decoder, outbox, finished)));
                    }
                    continue;
                }

                match inner.next().await {
                    Some(Ok(chunk)) => {
                        // Incremental decode: incomplete trailing multibyte
                        // sequences are held back instead of becoming U+FFFD.
                        buffer.push_str(&decoder.push(&chunk));
                    }
                    Some(Err(e)) => {
                        // The error ends the body, so whatever arrived before
                        // it is flushed rather than dropped with the buffer —
                        // a complete block and a half-received one both stay
                        // useful, and the half-received one parses to nothing.
                        tracing::warn!("SSE stream network error: {e}");
                        buffer.push_str(&decoder.finish());
                        let mut events = drain_sse_buffer(&mut buffer, &mut state);
                        events.push(StreamEvent::Error(ApiError::from(e)));
                        let (first, rest) = split_first(events).expect("the error event");
                        outbox = rest;
                        return Some((first, (inner, buffer, state, decoder, outbox, true)));
                    }
                    None => {
                        buffer.push_str(&decoder.finish());
                        let mut events = drain_sse_buffer(&mut buffer, &mut state);
                        // A body that ends with an open message — the
                        // provider closed the connection after a 200 and
                        // after `message_start` but before `message_stop` —
                        // is a cut-off answer, not a completion. Without
                        // this the half answer reported a clean turn, and
                        // nothing re-asked for the rest.
                        if state.message_opened && !state.message_closed {
                            events.push(StreamEvent::Error(ApiError::Response {
                                status: 500,
                                message:
                                    "the stream ended before the message completed (no message_stop)"
                                        .to_string(),
                            }));
                        }
                        let (first, rest) = split_first(events)?;
                        outbox = rest;
                        return Some((first, (inner, buffer, state, decoder, outbox, true)));
                    }
                }
            }
        },
    )
    .chain(futures::stream::once(async move { StreamEvent::StreamEnd }))
}

/// Parse a single SSE message block into zero or more `StreamEvent`s.
///
/// Read a usage object into the tracker's shape.
///
/// The two events that report usage do not use the same field set:
/// `message_start` carries the required `input_tokens` and the cache counters,
/// while `message_delta` is only obliged to carry the cumulative
/// `output_tokens`. A field absent here reads as zero, which is the right
/// default for a provider that omitted it — the caller decides what to fall
/// back to.
#[allow(clippy::cast_possible_truncation)]
fn usage_from_json(u: &serde_json::Value) -> UsageSummary {
    let count = |key: &str| u.get(key).and_then(serde_json::Value::as_u64).unwrap_or(0) as usize;
    UsageSummary {
        input_tokens: count("input_tokens"),
        output_tokens: count("output_tokens"),
        cache_read_tokens: count("cache_read_input_tokens"),
        cache_creation_tokens: count("cache_creation_input_tokens"),
    }
}

/// `message_delta` may carry both usage and stop reason; callers consume the
/// returned events in order.
fn parse_sse_message(message: &str, state: &mut SseParserState) -> Vec<StreamEvent> {
    // SSE allows one event to carry several `data:` lines, joined with a
    // newline into the event's payload. Taking only the first dropped every
    // field of a payload a proxy had re-wrapped.
    let mut data_lines: Vec<&str> = message
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with(':') && trimmed.starts_with("data:")
        })
        .collect();
    if data_lines.is_empty() {
        return Vec::new();
    }
    let joined = data_lines
        .iter_mut()
        .map(|line| line.strip_prefix("data:").unwrap_or(*line).trim_start())
        .collect::<Vec<_>>()
        .join("\n");
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&joined) else {
        return Vec::new();
    };
    parse_stream_event(&value, state)
}

/// One Anthropic streaming event's JSON, decoded into `StreamEvent`s.
///
/// Shared by the SSE parser and the event-stream decoder: Bedrock carries
/// the same event JSON, one object per binary frame, and both transports
/// must decode it identically.
fn parse_stream_event(value: &serde_json::Value, state: &mut SseParserState) -> Vec<StreamEvent> {
    let Some(event_type) = value.get("type").and_then(|v| v.as_str()) else {
        return Vec::new();
    };

    match event_type {
        "content_block_start" => {
            let Some(index) = value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|i| usize::try_from(i).ok())
            else {
                return Vec::new();
            };
            let Some(block) = value.get("content_block") else {
                return Vec::new();
            };
            match block.get("type").and_then(serde_json::Value::as_str) {
                // A thinking block may carry an initial fragment before the
                // delta stream; emit it through the same channels so the
                // assembler sees one ordered stream of thinking text.
                Some("thinking") => {
                    let mut out = Vec::new();
                    if let Some(thinking) = block
                        .get("thinking")
                        .and_then(serde_json::Value::as_str)
                        .filter(|t| !t.is_empty())
                    {
                        out.push(StreamEvent::ThinkingDelta(thinking.to_string()));
                    }
                    if let Some(signature) = block
                        .get("signature")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(StreamEvent::SignatureDelta(signature.to_string()));
                    }
                    out
                }
                Some("tool_use") => {
                    let Some(id) = block.get("id").and_then(serde_json::Value::as_str) else {
                        return Vec::new();
                    };
                    let Some(name) = block.get("name").and_then(serde_json::Value::as_str) else {
                        return Vec::new();
                    };
                    let id = id.to_string();
                    state.index_to_id.insert(index, id.clone());
                    let mut out = vec![StreamEvent::ToolCallBlockStart {
                        id: id.clone(),
                        name: name.to_string(),
                    }];
                    // Flush any input deltas that arrived before the mapping existed.
                    let deferred = std::mem::take(&mut state.deferred_deltas);
                    for (didx, delta) in deferred {
                        if didx == index {
                            out.push(StreamEvent::ToolCallInputDelta {
                                id: id.clone(),
                                delta,
                            });
                        } else {
                            state.deferred_deltas.push((didx, delta));
                        }
                    }
                    out
                }
                // A block the provider produced by running a tool itself.
                // There is nothing to assemble and nothing to execute: the
                // block arrives finished, and the only thing that matters is
                // that it goes back into the assistant turn unchanged.
                Some(block_type) if is_server_block_type(block_type) => {
                    vec![StreamEvent::ServerBlock(block.clone())]
                }
                _ => Vec::new(),
            }
        }
        "content_block_delta" => {
            let Some(index) = value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|i| usize::try_from(i).ok())
            else {
                return Vec::new();
            };
            let Some(delta) = value.get("delta") else {
                return Vec::new();
            };
            let Some(delta_type) = delta.get("type").and_then(serde_json::Value::as_str) else {
                return Vec::new();
            };
            match delta_type {
                "text_delta" => {
                    let Some(text) = delta.get("text").and_then(serde_json::Value::as_str) else {
                        return Vec::new();
                    };
                    if text.is_empty() {
                        Vec::new()
                    } else {
                        vec![StreamEvent::TextDelta(text.to_string())]
                    }
                }
                "thinking_delta" => {
                    let Some(thinking) = delta.get("thinking").and_then(serde_json::Value::as_str)
                    else {
                        return Vec::new();
                    };
                    if thinking.is_empty() {
                        Vec::new()
                    } else {
                        vec![StreamEvent::ThinkingDelta(thinking.to_string())]
                    }
                }
                "signature_delta" => {
                    let Some(signature) =
                        delta.get("signature").and_then(serde_json::Value::as_str)
                    else {
                        return Vec::new();
                    };
                    if signature.is_empty() {
                        Vec::new()
                    } else {
                        vec![StreamEvent::SignatureDelta(signature.to_string())]
                    }
                }
                "input_json_delta" => {
                    let Some(partial_json) = delta
                        .get("partial_json")
                        .and_then(serde_json::Value::as_str)
                    else {
                        return Vec::new();
                    };
                    let partial_json = partial_json.to_string();
                    if let Some(id) = state.index_to_id.get(&index) {
                        vec![StreamEvent::ToolCallInputDelta {
                            id: id.clone(),
                            delta: partial_json,
                        }]
                    } else {
                        // Mapping not yet established: buffer the delta
                        // until `content_block_start` registers the index.
                        state.deferred_deltas.push((index, partial_json));
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            }
        }
        "content_block_stop" => {
            let Some(index) = value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|i| usize::try_from(i).ok())
            else {
                return Vec::new();
            };
            let Some(id) = state.index_to_id.remove(&index) else {
                return Vec::new();
            };
            vec![StreamEvent::ToolCallBlockEnd {
                id,
                input: serde_json::Value::Null,
            }]
        }
        "message_start" => {
            // Hold the request's input tokens. Nothing is billable until a
            // `message_delta` closes the message, so emitting here would
            // double-count the moment the delta arrives.
            state.message_opened = true;
            state.start_usage = value
                .get("message")
                .and_then(|m| m.get("usage"))
                .map(usage_from_json);
            state.start_usage_spent = false;
            Vec::new()
        }
        "message_stop" => {
            // The message closed cleanly. Nothing to emit: the usage and the
            // stop reason already went out with `message_delta`, and the
            // engine treats `StreamEnd` as the finish line.
            state.message_closed = true;
            Vec::new()
        }
        "error" => {
            // Anthropic reports mid-stream failures after a 200 —
            // `overloaded_error` at peak hours is the common one. Dropping
            // the event made the half answer look like a finished turn, and
            // none of the engine's retry or fallback machinery saw it. The
            // subtype maps to an HTTP status so `is_retryable` decides, not
            // this parser.
            let subtype = value
                .get("error")
                .and_then(|e| e.get("type"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("api_error");
            let message = value
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or(subtype)
                .to_string();
            let status = match subtype {
                "overloaded_error" => 529,
                "rate_limit_error" => 429,
                "invalid_request_error" => 400,
                _ => 500,
            };
            vec![StreamEvent::Error(ApiError::Response { status, message })]
        }
        "message_delta" => {
            #[allow(clippy::cast_possible_truncation)]
            let usage = value.get("usage").map(|u| {
                let mut reported = usage_from_json(u);
                // The delta carries the cumulative output side, and the input
                // side only when the provider chooses to repeat it — the API
                // declares that field optional. Fall back to what
                // `message_start` declared, but never overwrite a value the
                // delta actually sent.
                if let Some(start) = state
                    .start_usage
                    .as_ref()
                    .filter(|_| !state.start_usage_spent)
                {
                    if u.get("input_tokens").is_none() {
                        reported.input_tokens = start.input_tokens;
                    }
                    if u.get("cache_read_input_tokens").is_none() {
                        reported.cache_read_tokens = start.cache_read_tokens;
                    }
                    if u.get("cache_creation_input_tokens").is_none() {
                        reported.cache_creation_tokens = start.cache_creation_tokens;
                    }
                }
                reported
            });
            // The held usage belongs to exactly one message.
            let start_was_spent = state.start_usage_spent;
            state.start_usage_spent = true;
            let stop_reason = value
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            // A stream that says nothing about usage at all still gets a
            // summary when it ends, provided `message_start` declared one.
            // Otherwise the engine's `usage` stays at its zero default and the
            // run reports zero tokens for work that was certainly billed —
            // indistinguishable, in the frame, from a provider that really did
            // charge nothing. The stop reason is what closes a message, so it
            // is the point at which the fallback is safe to emit.
            let usage = usage.or_else(|| {
                let start = state.start_usage.filter(|_| !start_was_spent)?;
                stop_reason.as_ref()?;
                Some(start)
            });
            let mut events = Vec::with_capacity(2);
            if let Some(u) = usage {
                if u.cache_read_tokens > 0 {
                    tracing::debug!(
                        provider = "anthropic",
                        cache_read_input_tokens = u.cache_read_tokens,
                        cache_creation_input_tokens = u.cache_creation_tokens,
                        "prompt cache hit"
                    );
                }
                events.push(StreamEvent::UsageSummary(u));
            }
            if let Some(r) = stop_reason {
                events.push(StreamEvent::StopReason(r));
            }
            events
        }
        _ => Vec::new(),
    }
}
/// Classify an error as retryable (transient): timeouts, name-resolution and
/// connection failures, cut-off streams, server errors and rate limits.
/// Auth/policy, TLS, decode and other 4xx errors are not.
///
/// This is the triage table's decision — there is one place that decides, so
/// the retry rule and the backoff rule cannot drift apart.
#[must_use]
pub fn is_retryable(error: &ApiError) -> bool {
    triage(error).is_retry()
}

fn parse_custom_headers(raw: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() {
                out.insert(key.to_string(), val.to_string());
            }
        }
    }
    out
}

fn parse_custom_headers_env() -> BTreeMap<String, String> {
    std::env::var("CODAPE_CUSTOM_HEADERS")
        .map_or_else(|_| BTreeMap::new(), |value| parse_custom_headers(&value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::{CostTracker, SharedCostTracker};
    use crate::test_utils::MockApiClient;

    #[tokio::test]
    async fn the_metered_client_records_non_streaming_usage() {
        let mock = MockApiClient::new();
        mock.enqueue_response("ok", 700, 300);
        let tracker = SharedCostTracker::new(CostTracker::new());
        let metered = MeteredClient::new(Box::new(mock), tracker.clone());
        let model = ModelId("test-model".into());

        let response = metered
            .create_message("sys", &[], &model, 100, &[])
            .await
            .expect("the mock answers");

        assert_eq!(response.usage.input_tokens, 700);
        // The usage reached the run's tracker — the accounting an unmetered
        // auxiliary call dropped on the floor (the audit's P2-4).
        let usage = tracker.session_usage();
        assert_eq!(usage.input_tokens, 700);
        assert_eq!(usage.output_tokens, 300);
    }

    #[tokio::test]
    async fn the_metered_client_records_the_streaming_usage_event_and_passes_it_through() {
        use futures::StreamExt;

        let mock = MockApiClient::new();
        let usage = crate::types::UsageSummary {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };
        mock.enqueue_stream(vec![
            StreamEvent::TextDelta("hi".into()),
            StreamEvent::UsageSummary(usage),
            StreamEvent::StreamEnd,
        ]);
        let tracker = SharedCostTracker::new(CostTracker::new());
        let metered = MeteredClient::new(Box::new(mock), tracker.clone());
        let model = ModelId("test-model".into());

        let stream = metered
            .create_message_streaming("sys", &[], &model, 100, &[])
            .await;
        let events: Vec<StreamEvent> = stream.collect().await;

        // The consumer still sees every event, including the usage summary.
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::UsageSummary(_)))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::StreamEnd))
        );
        // And the tracker saw it too.
        let recorded = tracker.session_usage();
        assert_eq!(recorded.input_tokens, 10);
        assert_eq!(recorded.output_tokens, 5);
    }

    #[test]
    fn reasoning_effort_parses_and_round_trips() {
        assert_eq!(ReasoningEffort::parse("low"), Some(ReasoningEffort::Low));
        assert_eq!(ReasoningEffort::parse("HIGH"), Some(ReasoningEffort::High));
        assert_eq!(
            ReasoningEffort::parse("XHigh"),
            Some(ReasoningEffort::XHigh)
        );
        assert_eq!(ReasoningEffort::parse("max"), Some(ReasoningEffort::Max));
        assert_eq!(
            ReasoningEffort::parse(" medium "),
            Some(ReasoningEffort::Medium)
        );
        assert_eq!(ReasoningEffort::parse("maximum"), None);
        assert_eq!(ReasoningEffort::High.as_str(), "high");
        assert_eq!(ReasoningEffort::XHigh.as_str(), "xhigh");
        assert_eq!(ReasoningEffort::Max.as_str(), "max");
        assert_eq!(
            "medium".parse::<ReasoningEffort>(),
            Ok(ReasoningEffort::Medium)
        );

        // The enum is serde-friendly, so a plugin or config file can carry it.
        let json = serde_json::to_string(&ReasoningEffort::Low).expect("serializes");
        assert_eq!(json, "\"low\"");
        let parsed: ReasoningEffort = serde_json::from_str("\"high\"").expect("deserializes");
        assert_eq!(parsed, ReasoningEffort::High);
        let parsed: ReasoningEffort = serde_json::from_str("\"xhigh\"").expect("deserializes");
        assert_eq!(parsed, ReasoningEffort::XHigh);

        // ALL is ordered cheapest-first, which is what the step-down relies on.
        assert_eq!(
            ReasoningEffort::ALL,
            [
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
                ReasoningEffort::Max,
            ]
        );
    }

    #[test]
    fn a_level_the_model_lacks_steps_down_to_one_it_has() {
        // 5.x has all five.
        let opus = ModelId("claude-opus-5-5".into());
        assert_eq!(
            supported_effort(&opus, ReasoningEffort::XHigh),
            Some(ReasoningEffort::XHigh)
        );
        assert_eq!(
            supported_effort(&opus, ReasoningEffort::Max),
            Some(ReasoningEffort::Max)
        );

        // Sonnet 4.6 has `max` but not `xhigh`.
        let sonnet_46 = ModelId("claude-sonnet-4-6".into());
        assert_eq!(
            supported_effort(&sonnet_46, ReasoningEffort::XHigh),
            Some(ReasoningEffort::High),
            "xhigh is not a 4.6 level, so it lands on high"
        );
        assert_eq!(
            supported_effort(&sonnet_46, ReasoningEffort::Max),
            Some(ReasoningEffort::Max)
        );

        // 4.5 has neither.
        let haiku_45 = ModelId("claude-haiku-4-5-20251001".into());
        assert_eq!(
            supported_effort(&haiku_45, ReasoningEffort::Max),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            supported_effort(&haiku_45, ReasoningEffort::Low),
            Some(ReasoningEffort::Low)
        );
    }

    fn count_cache_markers(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Object(object) => {
                usize::from(object.contains_key("cache_control"))
                    + object.values().map(count_cache_markers).sum::<usize>()
            }
            serde_json::Value::Array(items) => items.iter().map(count_cache_markers).sum::<usize>(),
            _ => 0,
        }
    }

    fn caching_body(message_count: usize, with_tools: bool) -> serde_json::Value {
        let messages: Vec<serde_json::Value> = (0..message_count)
            .map(|index| {
                if index + 1 == message_count {
                    serde_json::json!({"role": "user", "content": "latest question"})
                } else if index % 2 == 0 {
                    serde_json::json!({"role": "user", "content": "earlier question"})
                } else {
                    serde_json::json!({
                        "role": "assistant",
                        "content": [{"type": "text", "text": "earlier answer"}],
                    })
                }
            })
            .collect();
        let mut body = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "system": "You are Codape.",
            "messages": messages,
            "max_tokens": 1024,
        });
        if with_tools {
            body.as_object_mut().unwrap().insert(
                "tools".to_string(),
                serde_json::json!([
                    {"name": "Read", "description": "read", "input_schema": {}},
                    {"name": "Write", "description": "write", "input_schema": {}},
                ]),
            );
        }
        body
    }

    #[test]
    fn anthropic_body_marks_system_last_tool_and_last_two_messages() {
        let client = AnthropicApiClient::new(ApiConfig::new("k".into()).with_prompt_caching(true));
        let mut body = caching_body(4, true);
        client.maybe_apply_cache_breakpoints(&mut body);

        // System is converted to a block array so the marker has a home.
        assert_eq!(body["system"][0]["type"], "text");
        assert!(body["system"][0]["cache_control"].is_object());
        // Only the last tool is marked; tools are a stable prefix.
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
        // The sliding pair: last and second-to-last message.
        let messages = body["messages"].as_array().unwrap();
        assert!(messages[2]["content"][0]["cache_control"].is_object());
        assert!(messages[3]["content"][0]["cache_control"].is_object());
        assert!(messages[1]["content"][0].get("cache_control").is_none());
        // system + tool + two messages, and never more than the API cap.
        assert_eq!(count_cache_markers(&body), 4);
    }

    /// The working-tree snapshot is not part of the cached prefix.
    ///
    /// This is the defect that made every working turn re-write tens of
    /// kilobytes: the system string carried `git status` inside the one block
    /// the breakpoint covered, so the cumulative hash changed the moment a tool
    /// touched the tree. Splitting the snapshot into a trailing block puts the
    /// breakpoint ahead of it, and the prefix stays byte-identical across turns
    /// while only the snapshot is re-sent uncached.
    #[test]
    fn the_working_tree_snapshot_is_split_out_of_the_cached_prefix() {
        let stable = "You are Codape.\n\n=== BOUNDARY MARKER ===\n\nBe brief.";
        let snapshot =
            "## System Context\n\nCurrent branch: `main`\n\nGit status:\n```\nM src/lib.rs\n```";
        let mut body = serde_json::json!({
            "system": format!("{stable}\n\n{snapshot}"),
            "messages": [{"role": "user", "content": "hi"}],
        });
        apply_cache_breakpoints(&mut body);

        let blocks = body["system"].as_array().expect("a block array");
        assert_eq!(
            blocks.len(),
            2,
            "stable text and snapshot are separate: {blocks:?}"
        );
        assert_eq!(blocks[0]["text"], stable);
        assert_eq!(blocks[1]["text"], snapshot);
        assert!(
            blocks[0]["cache_control"].is_object(),
            "the breakpoint ends the stable block: {blocks:?}"
        );
        assert!(
            blocks[1].get("cache_control").is_none(),
            "the snapshot must not be inside the cached prefix: {blocks:?}"
        );

        // The property that matters: editing the tree changes only the tail.
        let mut next = serde_json::json!({
            "system": format!("{stable}\n\n## System Context\n\nCurrent branch: `main`\n\nGit status:\n```\nM src/lib.rs\nM src/main.rs\n```"),
            "messages": [{"role": "user", "content": "hi"}],
        });
        apply_cache_breakpoints(&mut next);
        let next_blocks = next["system"].as_array().expect("a block array");
        assert_eq!(
            next_blocks[0]["text"], blocks[0]["text"],
            "the cached prefix changed when the working tree did"
        );
        assert_ne!(next_blocks[1]["text"], blocks[1]["text"]);
    }

    /// A system prompt with no snapshot still becomes a single marked block,
    /// and does not gain a block from the split.
    #[test]
    fn a_system_prompt_without_a_snapshot_stays_one_block() {
        let mut body = serde_json::json!({
            "system": "You are Codape.",
            "messages": [{"role": "user", "content": "hi"}],
        });
        apply_cache_breakpoints(&mut body);

        let blocks = body["system"].as_array().expect("a block array");
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        assert_eq!(blocks[0]["text"], "You are Codape.");
        assert!(blocks[0]["cache_control"].is_object());
    }

    /// A system prompt that is *only* a snapshot is still marked: there is
    /// nothing to protect, and an unmarked prefix would cost more than the
    /// occasional miss.
    #[test]
    fn a_snapshot_only_system_prompt_is_still_marked() {
        let mut body = serde_json::json!({
            "system": "## System Context\n\nCurrent branch: `main`",
            "messages": [{"role": "user", "content": "hi"}],
        });
        apply_cache_breakpoints(&mut body);

        let blocks = body["system"].as_array().expect("a block array");
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        assert!(blocks[0]["cache_control"].is_object(), "{blocks:?}");
    }

    /// The split also applies to an array whose last block still fuses the
    /// snapshot onto the stable text.
    #[test]
    fn a_fused_array_block_is_split_before_marking() {
        let mut body = serde_json::json!({
            "system": [{
                "type": "text",
                "text": "You are Codape.\n\n## System Context\n\nCurrent branch: `main`",
            }],
            "messages": [{"role": "user", "content": "hi"}],
        });
        apply_cache_breakpoints(&mut body);

        let blocks = body["system"].as_array().expect("a block array");
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert_eq!(blocks[0]["text"], "You are Codape.");
        assert!(blocks[0]["cache_control"].is_object(), "{blocks:?}");
        assert!(blocks[1].get("cache_control").is_none(), "{blocks:?}");
    }

    /// A system prompt already sent as a block array is marked on its last
    /// block only, so a caller that builds the array itself never gets two
    /// markers.
    #[test]
    fn an_array_system_prompt_is_marked_on_its_last_block_only() {
        let mut body = serde_json::json!({
            "system": [
                {"type": "text", "text": "first part"},
                {"type": "text", "text": "second part"},
            ],
            "messages": [{"role": "user", "content": "hi"}],
        });
        apply_cache_breakpoints(&mut body);

        let blocks = body["system"].as_array().expect("still an array");
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].get("cache_control").is_none(), "{blocks:?}");
        assert!(blocks[1]["cache_control"].is_object(), "{blocks:?}");
    }

    /// An array whose last block has empty text is left unmarked: a marker on
    /// an empty prefix caches nothing.
    #[test]
    fn an_array_ending_in_empty_text_is_not_marked() {
        let mut body = serde_json::json!({
            "system": [
                {"type": "text", "text": "real content"},
                {"type": "text", "text": "   "},
            ],
            "messages": [{"role": "user", "content": "hi"}],
        });
        apply_cache_breakpoints(&mut body);

        let blocks = body["system"].as_array().expect("still an array");
        assert!(
            blocks
                .iter()
                .all(|block| block.get("cache_control").is_none()),
            "an empty block was marked: {blocks:?}"
        );
    }

    #[test]
    fn a_one_message_conversation_has_no_second_to_last_breakpoint() {
        let client = AnthropicApiClient::new(ApiConfig::new("k".into()).with_prompt_caching(true));
        let mut body = caching_body(1, true);
        client.maybe_apply_cache_breakpoints(&mut body);

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert!(messages[0]["content"][0]["cache_control"].is_object());
        // system + tool + the one message.
        assert_eq!(count_cache_markers(&body), 3);
    }

    #[test]
    fn prompt_caching_disabled_leaves_the_body_untouched() {
        let client = AnthropicApiClient::new(ApiConfig::new("k".into()).with_prompt_caching(false));
        let mut body = caching_body(4, true);
        client.maybe_apply_cache_breakpoints(&mut body);

        assert_eq!(count_cache_markers(&body), 0);
        assert_eq!(
            body["system"],
            serde_json::json!("You are Codape."),
            "the string form is kept when there is no marker to attach"
        );
    }

    #[test]
    fn prompt_caching_setting_and_env_resolve_in_the_right_order() {
        // Default on.
        assert!(prompt_caching_enabled(None, None));
        // The settings key can turn it off.
        assert!(!prompt_caching_enabled(Some(false), None));
        // The environment override wins over the setting in both directions.
        assert!(!prompt_caching_enabled(Some(true), Some("0")));
        assert!(prompt_caching_enabled(Some(false), Some("1")));
        // Unrecognised values are ignored rather than guessed at.
        assert_eq!(parse_prompt_caching(Some("maybe")), None);
        assert!(prompt_caching_enabled(None, Some("maybe")));
    }

    #[test]
    fn empty_prefixes_are_never_marked() {
        let mut body = serde_json::json!({
            "system": "   ",
            "messages": [{"role": "user", "content": ""}],
            "tools": [],
        });
        apply_cache_breakpoints(&mut body);
        assert_eq!(count_cache_markers(&body), 0);
    }

    #[test]
    fn a_session_without_effort_still_gets_a_default_thinking_budget() {
        let config = ApiConfig::new("k".into());
        let client = AnthropicApiClient::new(config);
        let mut body = serde_json::json!({"max_tokens": 1024});
        // An unknown model keeps the budget encoding (the glm-5.3-flash shape:
        // not in the adaptive families), so the default budget applies.
        let model = ModelId("glm-5.3-flash".into());
        client.apply_reasoning_effort(&mut body, &model, 1024);

        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(
            body["thinking"]["budget_tokens"],
            u64::from(DEFAULT_THINKING_BUDGET_TOKENS),
            "the default budget mirrors the reference harness's ~10k"
        );
        // The ceiling moves above the budget: thinking may not eat the whole
        // output allowance and leave nothing for the answer.
        assert_eq!(
            body["max_tokens"],
            u64::from(DEFAULT_THINKING_BUDGET_TOKENS) + 1024
        );
    }

    #[test]
    fn a_session_without_effort_leaves_adaptive_models_alone() {
        let config = ApiConfig::new("k".into());
        let client = AnthropicApiClient::new(config);
        let mut body = serde_json::json!({"max_tokens": 8192});
        // 5.x models take the adaptive encoding, which has no budget field:
        // nothing to default into, the request is untouched.
        let model = ModelId("claude-sonnet-5-20260101".into());
        client.apply_reasoning_effort(&mut body, &model, 8192);
        assert!(body.get("thinking").is_none(), "{body}");
        assert!(body.get("output_config").is_none(), "{body}");
    }

    #[test]
    fn an_explicit_effort_still_overrides_the_default_budget() {
        let config = ApiConfig::new("k".into()).with_reasoning_effort(ReasoningEffort::Low);
        let client = AnthropicApiClient::new(config);
        let mut body = serde_json::json!({"max_tokens": 8192});
        let model = ModelId("glm-5.3-flash".into());
        client.apply_reasoning_effort(&mut body, &model, 8192);
        assert_eq!(body["thinking"]["budget_tokens"], 1024, "{body}");
    }

    #[test]
    fn anthropic_effort_becomes_a_thinking_budget_on_a_legacy_model() {
        let config = ApiConfig::new("k".into()).with_reasoning_effort(ReasoningEffort::High);
        let client = AnthropicApiClient::new(config);
        let mut body = serde_json::json!({"max_tokens": 1024});
        // 4.5 and earlier accept only the extended-thinking encoding.
        let model = ModelId("claude-haiku-4-5-20251001".into());
        client.apply_reasoning_effort(&mut body, &model, 1024);

        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 16_384);
        // Anthropic rejects max_tokens <= budget_tokens, so the ceiling moves.
        assert_eq!(body["max_tokens"], 16_384 + 1024);
        assert!(
            body.get("output_config").is_none(),
            "effort rides inside thinking on this encoding"
        );
    }

    #[test]
    fn anthropic_keeps_a_max_tokens_above_the_budget() {
        let config = ApiConfig::new("k".into()).with_reasoning_effort(ReasoningEffort::Low);
        let client = AnthropicApiClient::new(config);
        let mut body = serde_json::json!({"max_tokens": 8192});
        let model = ModelId("claude-haiku-4-5-20251001".into());
        client.apply_reasoning_effort(&mut body, &model, 8192);
        assert_eq!(body["thinking"]["budget_tokens"], 1024);
        assert_eq!(
            body["max_tokens"], 8192,
            "a ceiling above the budget is left alone"
        );
    }

    /// A thinking budget is spent out of `max_tokens`, so a budget larger than
    /// the model's output cap produced a `max_tokens` above the cap — and the
    /// provider rejects the whole request rather than trimming it.
    ///
    /// Haiku 4.5 and the 3.5 generation are the reachable cases: neither is
    /// adaptive, so effort rides in a token budget, and their output caps are
    /// 64k and 8k. `effort=high` asks for 16 384, which is already over the
    /// 3.5 generation's 8 192 cap.
    #[test]
    fn a_thinking_budget_is_trimmed_to_the_models_output_cap() {
        let config = ApiConfig::new("k".into()).with_reasoning_effort(ReasoningEffort::High);
        let client = AnthropicApiClient::new(config);
        let mut body = serde_json::json!({"max_tokens": 1024});
        let model = ModelId("claude-3-5-sonnet-20241022".into());
        client.apply_reasoning_effort(&mut body, &model, 1024);

        let budget = body["thinking"]["budget_tokens"].as_u64().unwrap();
        assert_eq!(budget, 8_192 - 1024, "trimmed below the model's output cap");
        assert_eq!(
            body["max_tokens"], 8_192,
            "the ceiling lands exactly on the cap rather than above it"
        );
        assert!(body["max_tokens"].as_u64().unwrap() > budget);
    }

    /// The clamp is a correction, not a new default: a model this build does
    /// not know keeps whatever budget the (already stepped-down) effort level
    /// asks for, so nothing about a known-working gateway changes. An unknown
    /// model has no table entry, so `max` steps down to `high` — 16 384 — and
    /// the output-cap clamp finds nothing to trim.
    #[test]
    fn an_unknown_model_keeps_the_budget_its_effort_level_asks_for() {
        let config = ApiConfig::new("k".into()).with_reasoning_effort(ReasoningEffort::Max);
        let client = AnthropicApiClient::new(config);
        let mut body = serde_json::json!({"max_tokens": 1024});
        let model = ModelId("some-gateway-model".into());
        client.apply_reasoning_effort(&mut body, &model, 1024);
        assert_eq!(body["thinking"]["budget_tokens"], 16_384);
    }

    /// The bug this guards against: 4.7+ rejects `budget_tokens` outright, so
    /// a session on a 5.x model with `--effort` used to 400 on every turn.
    #[test]
    fn a_modern_model_gets_adaptive_thinking_not_a_budget() {
        for name in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-1",
            "claude-opus-4-7",
        ] {
            let config = ApiConfig::new("k".into()).with_reasoning_effort(ReasoningEffort::Medium);
            let client = AnthropicApiClient::new(config);
            let mut body = serde_json::json!({"max_tokens": 1024});
            let model = ModelId(name.into());
            client.apply_reasoning_effort(&mut body, &model, 1024);

            assert_eq!(body["thinking"]["type"], "adaptive", "{name}");
            assert!(
                body["thinking"].get("budget_tokens").is_none(),
                "{name} must not send a budget"
            );
            assert_eq!(body["output_config"]["effort"], "medium", "{name}");
            assert_eq!(
                body["max_tokens"], 1024,
                "{name}: the adaptive encoding has no budget to clear"
            );
        }
    }

    #[test]
    fn xhigh_reaches_a_5_x_model_and_steps_down_on_a_4_6() {
        let config = ApiConfig::new("k".into()).with_reasoning_effort(ReasoningEffort::XHigh);
        let client = AnthropicApiClient::new(config);

        let mut body = serde_json::json!({"max_tokens": 1024});
        let model = ModelId("claude-opus-5-5".into());
        client.apply_reasoning_effort(&mut body, &model, 1024);
        assert_eq!(body["output_config"]["effort"], "xhigh");
        assert_eq!(body["thinking"]["type"], "adaptive");

        // 4.6 has no `xhigh`; sending it would be a 400.
        let mut body = serde_json::json!({"max_tokens": 1024});
        let model = ModelId("claude-sonnet-4-6".into());
        client.apply_reasoning_effort(&mut body, &model, 1024);
        assert_eq!(body["output_config"]["effort"], "high");

        // On the legacy budget encoding the effort modulates the budget, and
        // a level the model lacks still steps down rather than 400ing.
        let config = ApiConfig::new("k".into()).with_reasoning_effort(ReasoningEffort::Max);
        let client = AnthropicApiClient::new(config);
        let mut body = serde_json::json!({"max_tokens": 1024});
        let model = ModelId("claude-haiku-4-5-20251001".into());
        client.apply_reasoning_effort(&mut body, &model, 1024);
        assert_eq!(
            body["thinking"]["budget_tokens"], 16_384,
            "4.5 tops out at high, so max lands on the high budget"
        );
    }

    #[test]
    fn a_4_6_model_uses_adaptive_because_the_budget_is_deprecated() {
        for name in ["claude-opus-4-6", "claude-sonnet-4-6"] {
            assert_eq!(
                ModelId(name.into()).thinking_encoding(),
                ThinkingEncoding::Adaptive,
                "{name}"
            );
        }
        for name in ["claude-haiku-4-5-20251001", "claude-sonnet-4-5"] {
            assert_eq!(
                ModelId(name.into()).thinking_encoding(),
                ThinkingEncoding::BudgetTokens,
                "{name}"
            );
        }
        // An unknown name is not assumed to be new.
        assert_eq!(
            ModelId("my-gateway-model".into()).thinking_encoding(),
            ThinkingEncoding::BudgetTokens
        );
    }

    #[test]
    fn effort_is_omitted_when_the_profile_has_no_equivalent() {
        let config = ApiConfig::new("k".into())
            .with_provider_profile("kimi")
            .with_reasoning_effort(ReasoningEffort::High);
        let client = AnthropicApiClient::new(config);
        let mut body = serde_json::json!({"max_tokens": 1024});
        client.apply_reasoning_effort(&mut body, &ModelId::opus(), 1024);
        // The field is omitted rather than sent to a provider that would
        // reject it; the warning is what makes that honest.
        assert!(body.get("thinking").is_none());
        assert_eq!(body["max_tokens"], 1024);
    }

    #[test]
    fn request_context_effort_wins_over_the_client_default() {
        let mut context = RequestContext::default();
        context.set_reasoning_effort(ReasoningEffort::Low);
        let config = ApiConfig::new("k".into())
            .with_reasoning_effort(ReasoningEffort::High)
            .with_request_context(context);
        assert_eq!(
            config.effective_reasoning_effort(),
            Some(ReasoningEffort::Low),
            "the per-turn context is more specific than the client default"
        );
    }

    #[test]
    fn effort_client_stamps_the_context_and_respects_an_existing_value() {
        let inner = AnthropicApiClient::new(ApiConfig::new("k".into()));
        let client = EffortClient::new(Box::new(inner), ReasoningEffort::High);

        let stamped = client.with_request_context(RequestContext::default());
        assert_eq!(client.effort(), ReasoningEffort::High);
        drop(stamped);

        // A caller that already chose an effort keeps it.
        let mut context = RequestContext::default();
        context.set_reasoning_effort(ReasoningEffort::Low);
        let unchanged = client.context_with_effort(context);
        assert_eq!(unchanged.reasoning_effort(), Some(ReasoningEffort::Low));
    }

    #[tokio::test]
    async fn missing_api_key_returns_auth_error() {
        let config = ApiConfig::new(String::new());
        let client = AnthropicApiClient::new(config);

        let result = client
            .create_message("system", &[], &ModelId::sonnet(), 1024, &[])
            .await;

        assert!(matches!(result, Err(ApiError::Auth(_))));
    }

    fn cloud_client(
        kind: crate::providers::cloud::ProviderKind,
        region: &str,
    ) -> AnthropicApiClient {
        let mut config = ApiConfig::new("test-key".into());
        config.base_url = crate::providers::default_base_url(kind, region);
        config.cloud = Some(crate::providers::cloud::CloudEndpoint::new(kind, region));
        AnthropicApiClient::new(config)
    }

    #[test]
    fn a_plain_endpoint_still_uses_the_anthropic_path() {
        let client = AnthropicApiClient::new(ApiConfig::new("k".into()));
        assert_eq!(
            client.request_url("claude-sonnet-4-6", false),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn bedrock_names_the_model_in_the_path_and_stamps_the_body() {
        let client = cloud_client(crate::providers::cloud::ProviderKind::Bedrock, "us-east-1");
        assert_eq!(
            client.request_url("claude-sonnet-4-6", false),
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/claude-sonnet-4-6/invoke"
        );
        // The streaming URL is the same as the blocking one: the Bedrock
        // stream endpoint speaks the AWS event-stream framing, which the SSE
        // parser cannot read, so Bedrock runs on the non-streaming endpoint
        // and converts the JSON to stream events.
        assert_eq!(
            client.request_url("claude-sonnet-4-6", true),
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/claude-sonnet-4-6/invoke"
        );

        let mut body = serde_json::json!({"model": "claude-sonnet-4-6", "max_tokens": 10});
        client.shape_body(&mut body, "claude-sonnet-4-6");
        assert_eq!(body["anthropic_version"], "bedrock-2023-05-31");
        // The model is in the path, so it leaves the body.
        assert!(body.get("model").is_none(), "{body}");
    }

    #[test]
    fn vertex_names_the_project_and_region_in_the_path() {
        let mut client = cloud_client(crate::providers::cloud::ProviderKind::Vertex, "us-central1");
        client.config.cloud = Some(
            crate::providers::cloud::CloudEndpoint::new(
                crate::providers::cloud::ProviderKind::Vertex,
                "us-central1",
            )
            .with_project("my-project"),
        );

        assert_eq!(
            client.request_url("claude-sonnet-4-6", false),
            "https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/\
             us-central1/publishers/anthropic/models/claude-sonnet-4-6:rawPredict"
        );

        let mut body = serde_json::json!({"model": "claude-sonnet-4-6"});
        client.shape_body(&mut body, "claude-sonnet-4-6");
        assert_eq!(body["anthropic_version"], "vertex-2023-10-16");
        // Vertex keeps the model in the body as well as the path.
        assert_eq!(body["model"], "claude-sonnet-4-6");
    }

    #[test]
    fn a_url_is_split_the_way_a_signature_needs() {
        assert_eq!(
            split_url("https://bedrock-runtime.us-east-1.amazonaws.com/model/m/invoke"),
            (
                "bedrock-runtime.us-east-1.amazonaws.com".to_string(),
                "/model/m/invoke".to_string(),
                String::new()
            )
        );
        assert_eq!(
            split_url("https://example.com/path?a=1&b=2"),
            (
                "example.com".to_string(),
                "/path".to_string(),
                "a=1&b=2".to_string()
            )
        );
        assert_eq!(
            split_url("https://example.com"),
            ("example.com".to_string(), "/".to_string(), String::new())
        );
    }

    #[tokio::test]
    async fn config_defaults_are_correct() {
        let config = ApiConfig::new("test_key".into());
        assert_eq!(config.base_url, "https://api.anthropic.com");
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.retry_backoff, Duration::from_secs(1));
        assert_eq!(config.request_timeout_secs, 120);
        assert_eq!(config.metadata_policy, MetadataPolicy::Session);
        assert_eq!(config.client_name, "cli");
    }

    #[tokio::test]
    async fn config_custom_timeout() {
        let config = ApiConfig::new("test_key".into()).with_timeout(60);
        assert_eq!(config.request_timeout_secs, 60);
    }

    /// A streaming answer that takes longer than the request timeout must
    /// still be delivered, as long as it keeps arriving.
    ///
    /// The streaming client used to be the plain one, whose `timeout` covers
    /// the whole response body. A turn that thought for longer than the
    /// deadline — a reasoning model on a hard step — was cut off mid-stream
    /// and reported as `transport error (timeout): error decoding response
    /// body`, even though the connection was healthy and the answer was on its
    /// way. A streaming client bounds the gap between chunks instead.
    #[tokio::test]
    async fn a_slow_stream_outlives_the_request_timeout() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        // Answer four SSE events, one every 400 ms. With a 1 s request
        // timeout that is a 1.6 s response: longer than the deadline whole,
        // but never a 1 s gap.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            if let Ok((mut socket, _)) = listener.accept() {
                let mut discard = [0_u8; 4096];
                let _ = socket.read(&mut discard);
                let events = [
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"a\"}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"b\"}}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                ];
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                );
                for event in events {
                    let _ = socket.flush();
                    std::thread::sleep(Duration::from_millis(400));
                    let _ = socket.write_all(event.as_bytes());
                }
                let _ = socket.flush();
            }
        });

        let mut config = ApiConfig::new("test_key".into()).with_timeout(1);
        config.base_url = format!("http://{address}");
        let client = AnthropicApiClient::new(config);

        let mut stream = client
            .create_message_streaming(
                "system",
                &[serde_json::json!({"role": "user", "content": "hi"})],
                &ModelId::sonnet(),
                16,
                &[],
            )
            .await;

        let mut text = String::new();
        let mut stop = None;
        while let Some(event) = futures::StreamExt::next(&mut stream).await {
            match event {
                StreamEvent::TextDelta(delta) => text.push_str(&delta),
                StreamEvent::StopReason(reason) => stop = Some(reason),
                StreamEvent::Error(error) => panic!("the slow stream failed: {error}"),
                _ => {}
            }
        }
        assert_eq!(text, "ab", "the slow stream lost text: {text:?}");
        assert_eq!(stop.as_deref(), Some("end_turn"));
    }

    /// The retry decision comes from how the request failed, not from what the
    /// failure says. It used to be `message.contains("timeout") ||
    /// message.contains("connect")` — so a rewording in the HTTP client, or a
    /// message that happened to contain "connect" for another reason, changed
    /// whether the client retried.
    #[test]
    fn is_retryable_reads_the_kind_not_the_message() {
        let transport = |class: ErrorClass, message: &str| ApiError::Transport {
            kind: class.transport_kind(),
            class,
            message: message.to_string(),
        };

        assert!(is_retryable(&transport(
            ErrorClass::Timeout,
            "something entirely different"
        )));
        assert!(is_retryable(&transport(ErrorClass::Connection, "")));

        // A message that mentions the words is not a timeout.
        assert!(!is_retryable(&transport(
            ErrorClass::Unknown,
            "timed out while connecting"
        )));
        // And one that is a failure of ours is not retryable either.
        assert!(!is_retryable(&ApiError::Http(
            "timeout while connecting".to_string()
        )));
    }

    /// An exhausted retry must say what it exhausted on.
    ///
    /// This is not cosmetic. The error is flattened twice after it is built:
    /// `provider_error_to_api` turns a `ProviderError::Unavailable` back into
    /// an `ApiError::Http` carrying only its message string, and the
    /// `error_during_execution` result frame records `err.to_string()`. So the
    /// `last_error_message` field is unreachable from the moment it is
    /// displayed — if the `Display` impl omits it, it is gone, and a rate
    /// limit cannot be told from a cut connection from a 500.
    ///
    /// That is exactly what a live benchmark run showed: three turns ended as
    /// `HTTP error: retry exhausted after 4 attempts` with no way to say why,
    /// while a direct probe of the same gateway answered 200 in under two
    /// seconds. The text was the only surviving evidence and it had thrown the
    /// cause away.
    #[test]
    fn an_exhausted_retry_reports_what_it_exhausted_on() {
        let error = ApiError::RetryExhausted {
            attempts: 4,
            last_error_message: "API error (529): overloaded".into(),
        };
        let rendered = error.to_string();
        assert!(
            rendered.contains("4 attempts"),
            "the count is missing: {rendered}"
        );
        assert!(
            rendered.contains("529") && rendered.contains("overloaded"),
            "the cause was dropped: {rendered}"
        );
        // The round trip through the string-only provider error must preserve
        // it too, because that is the path the result frame actually takes.
        let round_tripped = crate::provider::provider_error_to_api(
            crate::provider::classify_api_error("test", &error),
        );
        assert!(
            round_tripped.to_string().contains("529"),
            "flattening lost the cause: {round_tripped}"
        );
    }

    #[test]
    fn a_request_error_carries_its_kind() {
        // The conversion is what fills the kind in; a `reqwest::Error` cannot
        // be built here, so this pins the mapping the classification relies on.
        for (kind, retryable) in [
            (TransportError::Timeout, true),
            (TransportError::Connect, true),
            (TransportError::Other, false),
        ] {
            let class = match kind {
                TransportError::Timeout => ErrorClass::Timeout,
                TransportError::Connect => ErrorClass::Connection,
                TransportError::Other => ErrorClass::Unknown,
            };
            let error = ApiError::Transport {
                kind,
                class,
                message: String::new(),
            };
            assert_eq!(is_retryable(&error), retryable, "{kind}");
        }
    }

    // ─── Triage table ───────────────────────────────────────────────────────

    /// The triage table, one row per class. A permanent failure that is
    /// retried is the defect this table exists to prevent, so the failing
    /// rows matter as much as the retrying ones.
    #[test]
    fn triage_classifies_every_class_by_fact() {
        let transport = |class: ErrorClass| ApiError::Transport {
            kind: class.transport_kind(),
            class,
            message: String::new(),
        };

        let cases = [
            (
                transport(ErrorClass::Ssl),
                ErrorClass::Ssl,
                RetryAction::Fail,
            ),
            (
                transport(ErrorClass::Dns),
                ErrorClass::Dns,
                RetryAction::Retry,
            ),
            (
                transport(ErrorClass::Connection),
                ErrorClass::Connection,
                RetryAction::Retry,
            ),
            (
                transport(ErrorClass::Timeout),
                ErrorClass::Timeout,
                RetryAction::Retry,
            ),
            (
                transport(ErrorClass::Stream),
                ErrorClass::Stream,
                RetryAction::Retry,
            ),
            (
                transport(ErrorClass::Decode),
                ErrorClass::Decode,
                RetryAction::Fail,
            ),
            (
                ApiError::Response {
                    status: 429,
                    message: String::new(),
                },
                ErrorClass::RateLimit,
                RetryAction::RetryAfterRateLimit,
            ),
            (
                ApiError::Response {
                    status: 503,
                    message: String::new(),
                },
                ErrorClass::Server,
                RetryAction::Retry,
            ),
            (
                ApiError::Auth(String::new()),
                ErrorClass::Auth,
                RetryAction::Fail,
            ),
            (
                ApiError::AccessPolicy(String::new()),
                ErrorClass::AccessPolicy,
                RetryAction::Fail,
            ),
            (
                ApiError::Response {
                    status: 400,
                    message: String::new(),
                },
                ErrorClass::InvalidRequest,
                RetryAction::Fail,
            ),
            (
                ApiError::InvalidModel(String::new()),
                ErrorClass::InvalidRequest,
                RetryAction::Fail,
            ),
            (
                ApiError::Http(String::new()),
                ErrorClass::Unknown,
                RetryAction::Fail,
            ),
        ];

        for (error, class, action) in cases {
            let decision = triage(&error);
            assert_eq!(decision.class, class, "{error}");
            assert_eq!(decision.action, action, "{error}");
            assert_eq!(decision.is_retry(), !matches!(action, RetryAction::Fail));
        }
    }

    /// A TLS/certificate failure and a name that will not resolve are both
    /// "connect" failures to the HTTP client; the triage tells them apart by
    /// the `io::ErrorKind` underneath, not by the message.
    #[test]
    fn transport_facts_tell_tls_and_dns_from_a_refused_connection() {
        let connect = |io_kind| TransportFacts {
            connect: true,
            io_kind,
            ..TransportFacts::default()
        };

        assert_eq!(
            classify_transport_facts(connect(Some(std::io::ErrorKind::InvalidData))),
            ErrorClass::Ssl
        );
        assert_eq!(
            classify_transport_facts(connect(Some(std::io::ErrorKind::NotFound))),
            ErrorClass::Dns
        );
        assert_eq!(
            classify_transport_facts(connect(Some(std::io::ErrorKind::ConnectionRefused))),
            ErrorClass::Connection
        );
        assert_eq!(
            classify_transport_facts(connect(None)),
            ErrorClass::Connection
        );

        // A timeout is a timeout whatever else is also true.
        assert_eq!(
            classify_transport_facts(TransportFacts {
                timeout: true,
                connect: true,
                io_kind: Some(std::io::ErrorKind::InvalidData),
                ..TransportFacts::default()
            }),
            ErrorClass::Timeout
        );

        // A body that failed after a response arrived is a stream failure,
        // not a connect failure.
        assert_eq!(
            classify_transport_facts(TransportFacts {
                body: true,
                ..TransportFacts::default()
            }),
            ErrorClass::Stream
        );
        assert_eq!(
            classify_transport_facts(TransportFacts {
                decode: true,
                ..TransportFacts::default()
            }),
            ErrorClass::Decode
        );
        assert_eq!(
            classify_transport_facts(TransportFacts::default()),
            ErrorClass::Unknown
        );
    }

    /// A body cut short reports `decode` + `UnexpectedEof`; that is a stream
    /// failure, and retryable, not a decode failure.
    #[test]
    fn a_cut_stream_is_retryable_even_though_the_client_calls_it_decode() {
        let facts = TransportFacts {
            decode: true,
            io_kind: Some(std::io::ErrorKind::UnexpectedEof),
            ..TransportFacts::default()
        };
        assert_eq!(classify_transport_facts(facts), ErrorClass::Stream);
    }

    /// A permanent failure must not be retried, and the class must not be
    /// recoverable by wording the message differently.
    #[test]
    fn a_permanent_failure_is_not_retried_however_it_is_worded() {
        for message in ["timeout", "connection reset", "please retry", "429"] {
            let ssl = ApiError::Transport {
                kind: TransportError::Other,
                class: ErrorClass::Ssl,
                message: message.to_string(),
            };
            assert!(!is_retryable(&ssl), "ssl must not be retried: {message}");

            let auth = ApiError::Auth(message.to_string());
            assert!(!is_retryable(&auth), "auth must not be retried: {message}");
        }
    }

    /// A rate limit backs off further than a dropped connection, and the
    /// schedule is still exponential.
    #[test]
    fn backoff_follows_the_classification() {
        let base = Duration::from_secs(1);
        let connection = triage(&ApiError::Transport {
            kind: TransportError::Connect,
            class: ErrorClass::Connection,
            message: String::new(),
        });
        let rate_limit = triage(&ApiError::Response {
            status: 429,
            message: String::new(),
        });

        assert_eq!(retry_backoff_for(1, base, &connection), base);
        assert_eq!(
            retry_backoff_for(2, base, &connection),
            Duration::from_secs(2)
        );
        assert_eq!(
            retry_backoff_for(3, base, &connection),
            Duration::from_secs(4)
        );

        // The rate-limit floor wins over a short exponential backoff.
        assert_eq!(
            retry_backoff_for(1, base, &rate_limit),
            RATE_LIMIT_BACKOFF_FLOOR
        );
        assert_eq!(
            retry_backoff_for(4, base, &rate_limit),
            Duration::from_secs(8)
        );
    }

    #[test]
    fn is_retryable_detects_server_errors() {
        let err = ApiError::Response {
            status: 503,
            message: "overloaded".into(),
        };
        assert!(is_retryable(&err));
    }

    #[test]
    fn is_retryable_detects_rate_limits() {
        let err = ApiError::Response {
            status: 429,
            message: "rate limited".into(),
        };
        assert!(is_retryable(&err));
    }

    #[test]
    fn is_retryable_rejects_auth_errors() {
        let err = ApiError::Auth("invalid key".into());
        assert!(!is_retryable(&err));
    }

    #[test]
    fn model_routing_resolves_correctly() {
        assert_eq!(
            AnthropicApiClient::resolve_model(&ModelId::sonnet()),
            "claude-sonnet-5-5"
        );
        assert_eq!(
            AnthropicApiClient::resolve_model(&ModelId::opus()),
            "claude-opus-5-5"
        );
        assert_eq!(
            AnthropicApiClient::resolve_model(&ModelId::haiku()),
            "claude-haiku-5-5"
        );
    }

    #[test]
    fn parse_custom_headers_from_env() {
        let headers = parse_custom_headers("X-Test-Header: foo\nX-Trace: bar\ninvalid-line");
        assert_eq!(headers.get("X-Test-Header"), Some(&"foo".to_string()));
        assert_eq!(headers.get("X-Trace"), Some(&"bar".to_string()));
    }

    #[test]
    fn apply_standard_headers_sets_agent_identity_headers() {
        let mut config = ApiConfig::new("key".into());
        config.provider_profile = Some("dashscope".into());
        config.custom_headers.insert("X-Custom".into(), "1".into());
        let client = AnthropicApiClient::new(config);
        let req = client.client.post("https://example.com");
        let req = client.apply_standard_headers(req, "req-123");
        let built = req.build().expect("request should build");
        let headers = built.headers();
        assert!(headers.get("User-Agent").is_some());
        assert_eq!(headers.get("X-Codape-Client").unwrap(), "cli");
        assert_eq!(headers.get("X-Codape-Request-Id").unwrap(), "req-123");
        assert_eq!(headers.get("X-Custom").unwrap(), "1");
        assert_eq!(headers.get("X-DashScope-CacheControl").unwrap(), "enable");
    }

    #[test]
    fn attach_metadata_respects_policy() {
        let mut body = serde_json::json!({
            "model": "x",
            "messages": []
        });
        let client = AnthropicApiClient::new(ApiConfig::new("key".into()));
        client.attach_metadata(&mut body, "req-1");
        assert!(body.get("metadata").is_some());

        let mut body_no_meta = serde_json::json!({
            "model": "x",
            "messages": []
        });
        let cfg = ApiConfig::new("key".into()).with_metadata_policy(MetadataPolicy::None);
        let client = AnthropicApiClient::new(cfg);
        client.attach_metadata(&mut body_no_meta, "req-2");
        assert!(body_no_meta.get("metadata").is_none());
    }

    // ─── SSE parser tests ───────────────────────────────────────────────

    #[test]
    fn parse_sse_message_text_delta() {
        let msg = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n";
        let mut state = SseParserState::default();
        let events = parse_sse_message(msg, &mut state);
        assert!(matches!(events.as_slice(), [StreamEvent::TextDelta(t)] if t == "Hello"));
    }

    /// An in-stream `error` event — how Anthropic reports an overloaded
    /// backend after the 200 and the `message_start` — becomes a retryable
    /// `StreamEvent::Error`, not silence the engine reads as a finished turn.
    #[test]
    fn parse_sse_message_error_event() {
        let msg = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let mut state = SseParserState::default();
        let events = parse_sse_message(msg, &mut state);
        match events.as_slice() {
            [StreamEvent::Error(ApiError::Response { status, message })] => {
                assert_eq!(*status, 529, "overloaded maps to 529 and is retryable");
                assert_eq!(message, "Overloaded");
                assert!(is_retryable(&ApiError::Response {
                    status: 529,
                    message: "Overloaded".into(),
                }));
            }
            other => panic!("expected one Error event, got {other:?}"),
        }
    }

    /// `message_stop` is recorded on the state; a body that ends with the
    /// message still open is reported as a truncation the engine may retry,
    /// while a body that closed cleanly stays clean.
    #[tokio::test]
    async fn a_stream_without_message_stop_is_a_truncation() {
        let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n";
        let events = parse_sse_stream(futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]));
        let events: Vec<_> = events.collect().await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Error(ApiError::Response { message, .. }) if message.contains("message_stop"))),
            "a body that ends with an open message is a truncation: {events:?}"
        );

        // The clean shape closes the message and carries no error.
        let sse = format!(
            "{sse}event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\nevent: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":5}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
        );
        let events = parse_sse_stream(futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]));
        let events: Vec<_> = events.collect().await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::Error(_))),
            "a closed message is a normal end: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::StopReason(r) if r == "end_turn")),
            "{events:?}"
        );
    }

    #[test]
    fn parse_sse_message_tool_use_start() {
        let msg = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01ABC\",\"name\":\"read\",\"input\":{}}}\n\n";
        let mut state = SseParserState::default();
        let events = parse_sse_message(msg, &mut state);
        assert!(
            matches!(events.as_slice(), [StreamEvent::ToolCallBlockStart { id, name }] if id == "toolu_01ABC" && name == "read")
        );
        assert_eq!(state.index_to_id.get(&1), Some(&"toolu_01ABC".to_string()));
    }

    /// `server_tool_use` and its result are kept whole and never enter the
    /// local tool-call path: nothing here runs them, and a result routed
    /// through `tool_result` would be sent back as the client's own answer.
    #[test]
    fn parse_sse_message_server_tool_blocks_are_kept_verbatim() {
        let mut state = SseParserState::default();
        let started = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_01\",\"name\":\"web_search\",\"input\":{\"query\":\"rust\"}}}\n\n";
        let events = parse_sse_message(started, &mut state);
        let [StreamEvent::ServerBlock(block)] = events.as_slice() else {
            panic!("expected one server block, got {events:?}");
        };
        assert_eq!(block["type"], "server_tool_use");
        assert_eq!(block["name"], "web_search");
        assert!(
            state.index_to_id.is_empty(),
            "a server call is not a local call"
        );

        let result = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"web_search_tool_result\",\"tool_use_id\":\"srvtoolu_01\",\"content\":[]}}\n\n";
        let events = parse_sse_message(result, &mut state);
        assert!(
            matches!(events.as_slice(), [StreamEvent::ServerBlock(block)] if block["type"] == "web_search_tool_result"),
            "{events:?}"
        );
    }

    /// The client's own `tool_result` is not a server block, and neither is a
    /// block type that merely ends in `_tool_result`-like text elsewhere.
    #[test]
    fn server_block_types_are_recognised_precisely() {
        assert!(is_server_block_type("server_tool_use"));
        assert!(is_server_block_type("web_search_tool_result"));
        assert!(is_server_block_type("bash_code_execution_tool_result"));
        assert!(!is_server_block_type("tool_result"));
        assert!(!is_server_block_type("text"));
        assert!(!is_server_block_type("tool_use"));
    }

    /// The declaration is what the provider dispatches on: a server tool
    /// carries a versioned type and no schema, and adding a schema is the
    /// mistake this test exists to catch.
    #[test]
    fn server_tools_declare_a_versioned_type_and_no_schema() {
        let server = ToolInfo::server("web_search", "web_search_20260209");
        assert_eq!(
            server.request_declaration(),
            serde_json::json!({"type": "web_search_20260209", "name": "web_search"})
        );

        let client = ToolInfo {
            name: "Read".to_string(),
            description: "reads a file".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            kind: crate::tool_executor::ToolKind::Client,
        };
        let declared = client.request_declaration();
        assert_eq!(declared["name"], "Read");
        assert_eq!(declared["input_schema"]["type"], "object");
        assert!(
            declared.get("type").is_none(),
            "a client tool has no server type"
        );
    }

    #[test]
    fn parse_sse_message_input_json_delta() {
        let mut state = SseParserState::default();
        state.index_to_id.insert(1, "toolu_01ABC".to_string());

        let msg = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file\\\":\\\"test.txt\\\"}\"}}\n\n";
        let events = parse_sse_message(msg, &mut state);
        assert!(
            matches!(events.as_slice(), [StreamEvent::ToolCallInputDelta { id, delta }] if id == "toolu_01ABC" && delta == "{\"file\":\"test.txt\"}")
        );
    }

    #[test]
    fn parse_sse_message_content_block_stop() {
        let mut state = SseParserState::default();
        state.index_to_id.insert(1, "toolu_01ABC".to_string());

        let msg =
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n";
        let events = parse_sse_message(msg, &mut state);
        assert!(
            matches!(events.as_slice(), [StreamEvent::ToolCallBlockEnd { id, input }] if id == "toolu_01ABC" && input.is_null())
        );
        assert!(!state.index_to_id.contains_key(&1));
    }

    #[test]
    fn parse_sse_message_usage_summary() {
        let msg = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":100,\"output_tokens\":50}}\n\n";
        let mut state = SseParserState::default();
        let events = parse_sse_message(msg, &mut state);
        assert!(
            matches!(events.as_slice(), [StreamEvent::UsageSummary(u), StreamEvent::StopReason(r)] if u.input_tokens == 100 && u.output_tokens == 50 && r == "end_turn")
        );
    }

    /// `input_tokens` arrives with `message_start`, and `message_delta` is not
    /// obliged to repeat it.
    ///
    /// The API's own type definitions say so: `Usage.input_tokens` (in
    /// `message_start.message.usage`) is required, while
    /// `MessageDeltaUsage.input_tokens` is `Optional`. A provider that fills in
    /// only the cumulative `output_tokens` there is conforming, and the parser
    /// used to read usage exclusively from `message_delta` — so every request
    /// against such a provider was billed as zero input tokens, which is the
    /// one number a benchmark's cost most depends on.
    #[test]
    fn usage_input_tokens_are_read_from_message_start_when_delta_omits_them() {
        let mut state = SseParserState::default();
        let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":7028,\"output_tokens\":0}}}\n\n";
        let delta = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":265}}\n\n";

        let started = parse_sse_message(start, &mut state);
        assert!(
            started.is_empty(),
            "message_start on its own should not report a billable request yet: {started:?}"
        );

        let events = parse_sse_message(delta, &mut state);
        let usage = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::UsageSummary(u) => Some(*u),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no usage summary: {events:?}"));
        assert_eq!(
            usage.input_tokens, 7028,
            "the input tokens from message_start were lost: {usage:?}"
        );
        assert_eq!(usage.output_tokens, 265, "{usage:?}");
    }

    /// The other direction: when `message_delta` does carry `input_tokens`, its
    /// value is the cumulative one and must win.
    #[test]
    fn usage_input_tokens_from_message_delta_override_the_start() {
        let mut state = SseParserState::default();
        let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7000,\"output_tokens\":0}}}\n\n";
        let delta = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":7028,\"output_tokens\":265}}\n\n";

        parse_sse_message(start, &mut state);
        let events = parse_sse_message(delta, &mut state);
        let usage = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::UsageSummary(u) => Some(*u),
                _ => None,
            })
            .expect("no usage summary");
        assert_eq!(usage.input_tokens, 7028, "{usage:?}");
    }

    /// The held usage belongs to one message. A second `message_delta` in the
    /// same stream — retries and multi-message transports both produce them —
    /// must not inherit the first message's input tokens.
    #[test]
    fn held_message_start_usage_is_spent_by_one_delta_only() {
        let mut state = SseParserState::default();
        let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7028}}}\n\n";
        let first = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":265}}\n\n";
        let second = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\n";

        parse_sse_message(start, &mut state);
        let a = parse_sse_message(first, &mut state)
            .into_iter()
            .find_map(|e| match e {
                StreamEvent::UsageSummary(u) => Some(u),
                _ => None,
            })
            .expect("first delta reported no usage");
        let b = parse_sse_message(second, &mut state)
            .into_iter()
            .find_map(|e| match e {
                StreamEvent::UsageSummary(u) => Some(u),
                _ => None,
            })
            .expect("second delta reported no usage");

        assert_eq!(a.input_tokens, 7028, "{a:?}");
        assert_eq!(
            b.input_tokens, 0,
            "the second delta inherited the first message's input tokens: {b:?}"
        );
        assert_eq!(b.output_tokens, 7, "{b:?}");
    }

    /// A delta that carries no usage at all still reports what
    /// `message_start` declared, once the message is closed.
    ///
    /// This is the shape the paid benchmark run produced: no `message_delta`
    /// usage object to read. Leaving the engine's `usage` at its zero default
    /// made the run report zero tokens — indistinguishable from a provider
    /// that really charged nothing.
    #[test]
    fn usage_falls_back_to_message_start_when_the_delta_has_none() {
        let mut state = SseParserState::default();
        let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5823,\"output_tokens\":0}}}\n\n";
        let delta = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n";

        parse_sse_message(start, &mut state);
        let events = parse_sse_message(delta, &mut state);
        let usage = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::UsageSummary(u) => Some(*u),
                _ => None,
            })
            .unwrap_or_else(|| panic!("a declared usage was dropped: {events:?}"));
        assert_eq!(usage.input_tokens, 5823, "{usage:?}");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::StopReason(r) if r == "end_turn")),
            "the stop reason was lost: {events:?}"
        );
    }

    /// A delta with neither usage nor a stop reason closes nothing, so the
    /// held usage is not spent on it.
    #[test]
    fn usage_is_not_emitted_for_a_delta_without_a_stop_reason() {
        let mut state = SseParserState::default();
        let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5823}}}\n\n";
        let mid = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{}}\n\n";

        parse_sse_message(start, &mut state);
        let events = parse_sse_message(mid, &mut state);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, StreamEvent::UsageSummary(_))),
            "usage was emitted before the message closed: {events:?}"
        );
    }

    #[test]
    fn parse_sse_message_ignores_unknown_types() {
        let msg = "event: ping\ndata: {\"type\":\"ping\"}\n\n";
        let mut state = SseParserState::default();
        let events = parse_sse_message(msg, &mut state);
        assert!(events.is_empty());
    }

    #[test]
    fn parse_sse_message_ignores_text_block_start() {
        let msg = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n";
        let mut state = SseParserState::default();
        let events = parse_sse_message(msg, &mut state);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn parse_sse_stream_full_tool_call_sequence() {
        let sse = r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"I'll read the file."}}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_01XYZ","name":"read","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"file\":\"hello.txt\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":10,"output_tokens":20}}

event: message_stop
data: {"type":"message_stop"}

"#;

        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;

        assert_eq!(events.len(), 7); // text + tool_start + tool_delta + tool_end + usage + stop_reason + stream_end
        assert!(matches!(&events[0], StreamEvent::TextDelta(t) if t == "I'll read the file."));
        assert!(
            matches!(&events[1], StreamEvent::ToolCallBlockStart { id, name } if id == "toolu_01XYZ" && name == "read")
        );
        assert!(
            matches!(&events[2], StreamEvent::ToolCallInputDelta { id, delta } if id == "toolu_01XYZ" && delta == "{\"file\":\"hello.txt\"}")
        );
        assert!(
            matches!(&events[3], StreamEvent::ToolCallBlockEnd { id, .. } if id == "toolu_01XYZ")
        );
        assert!(
            matches!(&events[4], StreamEvent::UsageSummary(u) if u.input_tokens == 10 && u.output_tokens == 20)
        );
        assert!(matches!(&events[5], StreamEvent::StopReason(r) if r == "end_turn"));
    }

    #[tokio::test]
    async fn parse_sse_stream_captures_thinking_and_signature_deltas() {
        let sse = r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"I should "}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"read."}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-abc"}}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"ok"}}

event: message_stop
data: {"type":"message_stop"}

"#;

        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;

        assert!(matches!(&events[0], StreamEvent::ThinkingDelta(t) if t == "I should "));
        assert!(matches!(&events[1], StreamEvent::ThinkingDelta(t) if t == "read."));
        assert!(matches!(&events[2], StreamEvent::SignatureDelta(s) if s == "sig-abc"));
        assert!(matches!(&events[3], StreamEvent::TextDelta(t) if t == "ok"));
        assert!(matches!(events.last(), Some(StreamEvent::StreamEnd)));
    }

    #[tokio::test]
    async fn parse_sse_stream_stress_large_payload() {
        let large_text = "x".repeat(100_000);
        let sse = format!(
            "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{large_text}\"}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
        );

        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;

        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], StreamEvent::TextDelta(t) if t.len() == 100_000));
    }

    #[tokio::test]
    async fn parse_sse_stream_stress_fragmented_chunks() {
        // Send the SSE payload one byte at a time to stress the buffer accumulation
        let sse = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" fragmented \"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let chunks: Vec<Result<bytes::Bytes, reqwest::Error>> = sse
            .bytes()
            .map(|b| Ok(bytes::Bytes::from(vec![b])))
            .collect();

        let stream = futures::stream::iter(chunks);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;

        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], StreamEvent::TextDelta(t) if t == " fragmented "));
    }

    #[tokio::test]
    async fn parse_sse_stream_stress_multiple_tool_calls() {
        use std::fmt::Write as _;

        let mut sse = String::new();
        for i in 0..50 {
            let _ = write!(
                sse,
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{i},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"tool_{i}\",\"name\":\"read\",\"input\":{{}}}}}}\n\n"
            );
            let _ = write!(
                sse,
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":{i},\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{{\\\"file\\\":\\\"f{i}.txt\\\"}}\"}}}}\n\n"
            );
            let _ = write!(
                sse,
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{i}}}\n\n"
            );
        }
        sse.push_str("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");

        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;

        let tool_starts = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::ToolCallBlockStart { .. }))
            .count();
        let tool_deltas = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::ToolCallInputDelta { .. }))
            .count();
        let tool_ends = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::ToolCallBlockEnd { .. }))
            .count();

        assert_eq!(tool_starts, 50);
        assert_eq!(tool_deltas, 50);
        assert_eq!(tool_ends, 50);
    }

    #[tokio::test]
    async fn parse_sse_stream_handles_malformed_data_gracefully() {
        let sse = "event: content_block_delta\ndata: not valid json\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n";
        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;

        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], StreamEvent::TextDelta(t) if t == "ok"));
    }

    #[tokio::test]
    async fn parse_sse_stream_empty_body() {
        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(""))]);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], StreamEvent::StreamEnd));
    }

    /// A body that ends without the blank line after its last event still has
    /// that event, and the last event is the one that matters: the stop reason
    /// and the usage arrive once, on `message_delta`.
    ///
    /// Every other test in this module ends its payload with `\n\n`, which is
    /// exactly why this went unseen — the repo's own cassettes come from a
    /// gateway that terminates its last block.
    #[tokio::test]
    async fn parse_sse_stream_keeps_an_unterminated_last_event() {
        let sse = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":7028,\"output_tokens\":265}}";
        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;

        assert!(
            matches!(&events[0], StreamEvent::TextDelta(t) if t == "ok"),
            "the terminated event was lost too: {events:?}"
        );
        assert!(
            matches!(
                &events[1],
                StreamEvent::UsageSummary(u) if u.input_tokens == 7028 && u.output_tokens == 265
            ),
            "the unterminated last event was dropped: {events:?}"
        );
        assert!(
            matches!(&events[2], StreamEvent::StopReason(r) if r == "end_turn"),
            "the stop reason that closes the turn was dropped: {events:?}"
        );
        assert!(matches!(events.last(), Some(StreamEvent::StreamEnd)));
    }

    /// The other half: a body cut off mid-event. Flushing the buffer must not
    /// invent an event out of half a JSON object — a partial text delta would
    /// be replayed to the reader as if the provider had said it.
    #[tokio::test]
    async fn parse_sse_stream_does_not_invent_an_event_from_a_partial_block() {
        let sse = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"complete\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"trunc";
        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;

        let texts: Vec<&String> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            ["complete"],
            "a half-received block produced an event: {events:?}"
        );
        assert!(matches!(events.last(), Some(StreamEvent::StreamEnd)));
    }

    /// A network error gets the events that arrived before it, followed by the
    /// error — dropping the buffer instead would lose a whole turn's cost.
    #[tokio::test]
    async fn parse_sse_stream_flushes_before_reporting_a_network_error() {
        // Unterminated on purpose: a terminated block is drained by the normal
        // boundary path, so only this shape reaches the error branch with
        // anything still in the buffer.
        let good = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":11,\"output_tokens\":22}}";
        // A port bound and released: connecting to it is refused at once, so
        // the test needs no network and no fixed port number.
        let refused = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("addr")
        };
        let error = reqwest::Client::new()
            .get(format!("http://{refused}/"))
            .send()
            .await
            .expect_err("a released port refuses the connection");
        let chunks: Vec<Result<bytes::Bytes, reqwest::Error>> =
            vec![Ok(bytes::Bytes::from(good)), Err(error)];
        let stream = futures::stream::iter(chunks);
        let events: Vec<StreamEvent> = parse_sse_stream(stream).collect().await;

        assert!(
            matches!(
                &events[0],
                StreamEvent::UsageSummary(u) if u.input_tokens == 11 && u.output_tokens == 22
            ),
            "the usage that arrived before the error was dropped: {events:?}"
        );
        assert!(
            matches!(&events[1], StreamEvent::StopReason(r) if r == "end_turn"),
            "the stop reason that arrived before the error was dropped: {events:?}"
        );
        assert!(
            matches!(&events[2], StreamEvent::Error(_)),
            "the error did not follow the flushed events: {events:?}"
        );
    }
}
