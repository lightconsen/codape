//! The Anthropic client: request shaping, auth, headers, and the trait impl.

use std::time::Duration;

use futures::{Stream, StreamExt};
use reqwest::Client;
use tokio::time::sleep;
use uuid::Uuid;

use crate::tool_executor::ToolInfo;
use crate::types::{ModelId, ThinkingEncoding};

use super::sse::{
    apply_cache_breakpoints, parse_anthropic_json, parse_sse_stream, parse_stream_event,
};
use super::{
    ApiClient, ApiConfig, ApiError, ApiResponse, DEFAULT_THINKING_BUDGET_TOKENS, ErrorClass,
    ErrorTriage, MetadataPolicy, Pin, ProviderApiStyle, ReasoningEffortSupport, RequestContext,
    ResolvedProviderProfile, RetryAction, SseParserState, StreamEvent, header_value, is_retryable,
    retry_backoff_for, split_url, supported_effort, triage,
};

/// Anthropic API client implementation.
///
/// Supports:
/// - API key authentication via `x-api-key` header
/// - Anthropic version header
/// - Exponential backoff retry for transient failures
/// - Model routing based on `ModelId`
#[derive(Debug, Clone)]
pub struct AnthropicApiClient {
    pub(super) config: ApiConfig,
    pub(super) client: Client,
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
    pub(super) stream_client: Client,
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
    pub(super) fn resolve_model(model: &ModelId) -> &str {
        &model.0
    }

    /// Returns true if this is the official Anthropic API.
    pub(super) fn is_anthropic_api(&self) -> bool {
        let url = self
            .config
            .base_url
            .strip_suffix('/')
            .unwrap_or(&self.config.base_url);
        url == "https://api.anthropic.com"
    }

    pub(super) fn user_agent() -> String {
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
    pub(super) const fn cloud_lacks_sse_streaming(
        kind: crate::providers::cloud::ProviderKind,
    ) -> bool {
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
    pub(super) fn request_url(&self, model_name: &str, streaming: bool) -> String {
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
    pub(super) fn shape_body(&self, body: &mut serde_json::Value, model_name: &str) {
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
    pub(super) fn reasoning_effort_support(&self) -> ReasoningEffortSupport {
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
    pub(super) fn apply_reasoning_effort(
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
            // The Anthropic client always speaks Anthropic Messages, so a
            // budget-token model can carry a thinking budget on any endpoint it
            // reaches — first-party, cloud, or a custom Anthropic-compatible
            // gateway. Gating on the provider profile's effort support left a
            // custom gateway (the Terminal-Bench glm-5.3-flash setup, profile
            // "custom" -> Unsupported) with no default budget, so reasoning
            // walled at the output ceiling and the turn died error_no_output.
            // The encoding is the real gate: an adaptive model has no budget
            // field to default into.
            if model.thinking_encoding() != ThinkingEncoding::BudgetTokens {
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
    pub(super) fn apply_auth(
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
    pub(super) fn maybe_apply_cache_breakpoints(&self, body: &mut serde_json::Value) {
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

    pub(super) fn profile_name(&self) -> &'static str {
        self.resolved_profile().name
    }

    pub(super) fn log_request_start(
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

    pub(super) fn log_response(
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

    pub(super) fn format_error_message(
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

    pub(super) fn build_metadata_user_id(&self, request_id: &str) -> String {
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

    pub(super) fn apply_standard_headers(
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

    pub(super) fn attach_metadata(&self, body: &mut serde_json::Value, request_id: &str) {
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
