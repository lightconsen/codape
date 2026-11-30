//! OpenAI-compatible API provider.
//!
//! Supports any provider that uses the OpenAI chat completions API format,
//! including OpenAI, Groq, Together, Fireworks, and self-hosted endpoints.

use crate::api_client::{ApiError, ApiResponse, RequestContext, StreamEvent};
use crate::provider::{
    Provider, ProviderApiStyle, ProviderCapabilities, ProviderError, ReasoningEffortSupport,
    ResolvedProviderProfile, classify_api_error,
};
use crate::types::{ModelId, ThinkingBlock, ToolCall, UsageSummary};
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use reqwest::Client;
use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use tokio::time::{Duration, sleep};
use uuid::Uuid;

/// OpenAI-compatible API provider.
#[derive(Debug, Clone)]
pub struct OpenAiCompatibleProvider {
    name: String,
    base_url: String,
    api_key: String,
    client: Client,
    api_style: ProviderApiStyle,
    model_map: std::collections::HashMap<String, String>,
    provider_profile: Option<String>,
    default_headers: BTreeMap<String, String>,
    session_id: Option<String>,
    device_id: Option<String>,
    request_context: Option<RequestContext>,
    client_name: String,
    max_retries: u32,
    retry_backoff: Duration,
}

impl OpenAiCompatibleProvider {
    /// Create a new OpenAI-compatible provider.
    ///
    /// # Arguments
    /// * `name` — Provider display name (e.g., "openai", "groq").
    /// * `base_url` — API base URL (e.g., "<https://api.openai.com>").
    /// * `api_key` — API key for authentication.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            client: Client::new(),
            api_style: ProviderApiStyle::OpenAiChat,
            model_map: std::collections::HashMap::new(),
            provider_profile: None,
            default_headers: BTreeMap::new(),
            session_id: std::env::var("CODAPE_SESSION_ID").ok(),
            device_id: std::env::var("CODAPE_DEVICE_ID").ok(),
            request_context: None,
            client_name: "cli".into(),
            max_retries: 3,
            retry_backoff: Duration::from_secs(1),
        }
    }

    /// Map a generic model ID to this provider's model string.
    #[must_use]
    pub fn with_model_map(mut self, map: std::collections::HashMap<String, String>) -> Self {
        self.model_map = map;
        self
    }

    /// Set a provider profile hint used to shape transport headers/metadata.
    #[must_use]
    pub fn with_provider_profile(mut self, profile: impl Into<String>) -> Self {
        self.provider_profile = Some(profile.into());
        self
    }

    /// Set the OpenAI API style explicitly.
    #[must_use]
    pub const fn with_api_style(mut self, api_style: ProviderApiStyle) -> Self {
        self.api_style = api_style;
        self
    }

    /// Add default headers to each request.
    #[must_use]
    pub fn with_default_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.default_headers = headers;
        self
    }

    /// Set explicit session/device context used in headers and metadata.
    #[must_use]
    pub fn with_session_context(
        mut self,
        session_id: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Self {
        self.session_id = Some(session_id.into());
        self.device_id = Some(device_id.into());
        self
    }

    /// Attach per-request context propagated from the engine/router.
    #[must_use]
    pub fn with_request_context(mut self, context: RequestContext) -> Self {
        self.request_context = Some(context);
        self
    }

    const fn request_context(&self) -> Option<&RequestContext> {
        self.request_context.as_ref()
    }

    fn effective_api_style(&self) -> ProviderApiStyle {
        if let Some(style) = self
            .request_context()
            .and_then(|ctx| ctx.provider_hints.get("api_style"))
        {
            let lowered = style.to_ascii_lowercase();
            if lowered.contains("responses") {
                return ProviderApiStyle::OpenAiResponses;
            }
            if lowered.contains("chat") {
                return ProviderApiStyle::OpenAiChat;
            }
        }
        self.resolved_profile().api_style
    }

    /// Set retry policy.
    #[must_use]
    pub const fn with_retries(mut self, max_retries: u32, backoff: Duration) -> Self {
        self.max_retries = max_retries;
        self.retry_backoff = backoff;
        self
    }

    fn resolve_model_inner(&self, model: &ModelId) -> String {
        self.model_map
            .get(&model.0)
            .cloned()
            .unwrap_or_else(|| model.0.clone())
    }

    fn resolved_profile(&self) -> ResolvedProviderProfile {
        ResolvedProviderProfile::resolve(
            self.provider_profile.as_deref(),
            &self.base_url,
            self.api_style,
        )
    }

    fn log_request_start(
        &self,
        request_id: &str,
        model: &str,
        streaming: bool,
        tool_count: usize,
        tool_fallback: bool,
    ) {
        tracing::info!(
            provider = self.name(),
            profile = self.resolved_profile().name,
            request_id = %request_id,
            model,
            base_url = %self.base_url,
            streaming,
            tool_count,
            tool_fallback,
            "provider request started"
        );
    }

    async fn with_retry<F, Fut, T>(&self, operation: F) -> Result<T, ApiError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, ApiError>>,
    {
        let mut last_error = None;
        for attempt in 0..=self.max_retries {
            if attempt > 0 {
                // The shared backoff, not a private exponential: a 429 the
                // triage recognizes comes back after the rate-limit floor,
                // not the raw doubling this path used to run — which
                // re-hit the limit at attempt 1 and gave up sooner than the
                // Anthropic path treating the same response.
                let triage = crate::api_client::triage(
                    last_error.as_ref().expect("a retry implies a prior error"),
                );
                sleep(crate::api_client::retry_backoff_for(
                    attempt,
                    self.retry_backoff,
                    &triage,
                ))
                .await;
            }
            match operation().await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    // One retry decision, shared with the Anthropic client:
                    // the private copy here only matched `Http(_)` and a
                    // status list, so a transport timeout or a dropped
                    // connection on this path never retried at all while the
                    // same failure on the Anthropic path did.
                    if crate::api_client::is_retryable(&e) {
                        last_error = Some(e);
                    } else {
                        return Err(e);
                    }
                }
            }
        }
        Err(ApiError::RetryExhausted {
            attempts: self.max_retries + 1,
            last_error_message: last_error.unwrap().to_string(),
        })
    }

    fn is_openai_api(&self) -> bool {
        self.base_url.contains("openai.com")
    }

    fn user_agent() -> String {
        format!(
            "Codape/{} ({}; {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    }

    fn apply_standard_headers(
        &self,
        mut req: reqwest::RequestBuilder,
        request_id: &str,
    ) -> reqwest::RequestBuilder {
        req = req
            .header("User-Agent", Self::user_agent())
            .header("X-Codape-Client", &self.client_name)
            .header("X-Codape-Request-Id", request_id);
        if let Some(session_id) = self
            .request_context()
            .and_then(|ctx| ctx.session_id.clone())
            .or_else(|| self.session_id.clone())
            .or_else(|| std::env::var("CODAPE_SESSION_ID").ok())
            && !session_id.trim().is_empty()
        {
            req = req.header("X-Codape-Session-Id", session_id);
        }
        if let Some(agent_id) = self.request_context().and_then(|ctx| ctx.agent_id.clone())
            && !agent_id.trim().is_empty()
        {
            req = req.header("X-Codape-Agent-Id", agent_id);
        }
        if self.resolved_profile().name == "dashscope" {
            req = req
                .header("X-DashScope-UserAgent", Self::user_agent())
                .header("X-DashScope-AuthType", "api_key")
                .header("X-DashScope-CacheControl", "enable");
        }
        for (k, v) in &self.default_headers {
            req = req.header(k, v);
        }
        req
    }

    fn build_metadata_user_id(&self, request_id: &str) -> String {
        let session_id = self
            .request_context()
            .and_then(|ctx| ctx.session_id.clone())
            .or_else(|| self.session_id.clone())
            .or_else(|| std::env::var("CODAPE_SESSION_ID").ok())
            .unwrap_or_else(|| "unknown".into());
        let device_id = self
            .request_context()
            .and_then(|ctx| ctx.device_id.clone())
            .or_else(|| self.device_id.clone())
            .or_else(|| std::env::var("CODAPE_DEVICE_ID").ok())
            .unwrap_or_else(|| "unknown".into());
        serde_json::json!({
            "device_id": device_id,
            "session_id": session_id,
            "turn_id": self.request_context().and_then(|ctx| ctx.turn_id.clone()).unwrap_or_else(|| "unknown".into()),
            "agent_id": self.request_context().and_then(|ctx| ctx.agent_id.clone()).unwrap_or_else(|| "main".into()),
            "client": self.client_name,
            "request_id": request_id,
        })
        .to_string()
    }

    fn attach_metadata(&self, body: &mut serde_json::Value, request_id: &str) {
        if let Some(obj) = body.as_object_mut() {
            if obj.contains_key("metadata") {
                return;
            }
            let session_id = self
                .request_context()
                .and_then(|ctx| ctx.session_id.clone())
                .or_else(|| self.session_id.clone())
                .or_else(|| std::env::var("CODAPE_SESSION_ID").ok())
                .unwrap_or_else(|| "unknown".to_string());
            obj.insert(
                "metadata".to_string(),
                serde_json::json!({
                    "user_id": self.build_metadata_user_id(request_id),
                    "session_context": {
                        "session_id": session_id,
                        "turn_id": self.request_context().and_then(|ctx| ctx.turn_id.clone()).unwrap_or_else(|| "unknown".into()),
                        "agent_id": self.request_context().and_then(|ctx| ctx.agent_id.clone()).unwrap_or_else(|| "main".into()),
                    },
                }),
            );
        }
    }

    /// Apply a reasoning effort to the request body, when this endpoint has an
    /// equivalent for it.
    ///
    /// OpenAI-style endpoints take `reasoning_effort` (Chat Completions) or
    /// `reasoning.effort` (Responses). Their ladder stops at `high`, so the two
    /// Anthropic-only levels above it are sent as `high` rather than as a value
    /// the endpoint would reject. A provider with no verified equivalent is
    /// left untouched and a warning names it, so the user's `--effort` is never
    /// dropped in silence.
    fn apply_reasoning_effort(&self, body: &mut serde_json::Value, style: ProviderApiStyle) {
        let Some(effort) = self
            .request_context()
            .and_then(RequestContext::reasoning_effort)
        else {
            return;
        };
        match self.resolved_profile().reasoning_effort_support() {
            ReasoningEffortSupport::OpenAiReasoningEffort => {
                let Some(object) = body.as_object_mut() else {
                    return;
                };
                // `xhigh` and `max` are Anthropic levels; this ladder ends at
                // `high`, and sending anything else is a 400.
                let effort = match effort {
                    crate::api_client::ReasoningEffort::XHigh
                    | crate::api_client::ReasoningEffort::Max => {
                        crate::api_client::ReasoningEffort::High
                    }
                    other => other,
                };
                if style == ProviderApiStyle::OpenAiResponses {
                    object.insert(
                        "reasoning".into(),
                        serde_json::json!({ "effort": effort.as_str() }),
                    );
                } else {
                    object.insert(
                        "reasoning_effort".into(),
                        serde_json::json!(effort.as_str()),
                    );
                }
            }
            ReasoningEffortSupport::AnthropicThinking | ReasoningEffortSupport::Unsupported => {
                tracing::warn!(
                    provider = %self.name,
                    effort = %effort,
                    "provider has no reasoning-effort control; the request omits it"
                );
            }
        }
    }

    fn build_chat_request_body(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[crate::tool_executor::ToolInfo],
        request_id: &str,
        stream: bool,
    ) -> serde_json::Value {
        let mut body_messages = vec![serde_json::json!({
            "role": "system",
            "content": system,
        })];
        body_messages.extend(anthropic_to_chat(messages));

        let mut body = serde_json::json!({
            "model": self.resolve_model_inner(model),
            "messages": body_messages,
            "max_tokens": max_tokens,
        });
        if stream {
            body.as_object_mut()
                .unwrap()
                .insert("stream".into(), true.into());
            body.as_object_mut().unwrap().insert(
                "stream_options".into(),
                serde_json::json!({
                    "include_usage": true
                }),
            );
        }
        self.attach_metadata(&mut body, request_id);

        if !tools.is_empty() && self.resolved_profile().capabilities.tool_use {
            let tools_json: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect();
            body.as_object_mut()
                .unwrap()
                .insert("tools".to_string(), serde_json::Value::Array(tools_json));
            body.as_object_mut()
                .unwrap()
                .insert("tool_choice".to_string(), "auto".into());
        }

        self.apply_reasoning_effort(&mut body, ProviderApiStyle::OpenAiChat);
        body
    }

    fn build_responses_request_body(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[crate::tool_executor::ToolInfo],
        request_id: &str,
        stream: bool,
    ) -> serde_json::Value {
        let mut input = vec![serde_json::json!({
            "role": "system",
            "content": [{"type": "input_text", "text": system}],
        })];
        input.extend(anthropic_to_responses(messages));

        let mut body = serde_json::json!({
            "model": self.resolve_model_inner(model),
            "input": input,
            "max_output_tokens": max_tokens,
        });
        if stream {
            body.as_object_mut()
                .unwrap()
                .insert("stream".into(), true.into());
        }
        self.attach_metadata(&mut body, request_id);

        if !tools.is_empty() && self.resolved_profile().capabilities.tool_use {
            let tools_json: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    })
                })
                .collect();
            body.as_object_mut()
                .unwrap()
                .insert("tools".to_string(), serde_json::Value::Array(tools_json));
            body.as_object_mut()
                .unwrap()
                .insert("tool_choice".to_string(), "auto".into());
        }

        self.apply_reasoning_effort(&mut body, ProviderApiStyle::OpenAiResponses);
        body
    }

    fn build_request_body(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[crate::tool_executor::ToolInfo],
        request_id: &str,
        stream: bool,
    ) -> serde_json::Value {
        match self.effective_api_style() {
            ProviderApiStyle::OpenAiResponses => self.build_responses_request_body(
                system, messages, model, max_tokens, tools, request_id, stream,
            ),
            _ => self.build_chat_request_body(
                system, messages, model, max_tokens, tools, request_id, stream,
            ),
        }
    }

    fn parse_usage(value: &serde_json::Value) -> crate::types::UsageSummary {
        #[allow(clippy::cast_possible_truncation)]
        {
            crate::types::UsageSummary {
                input_tokens: value["prompt_tokens"].as_u64().unwrap_or(0) as usize,
                output_tokens: value["completion_tokens"].as_u64().unwrap_or(0) as usize,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            }
        }
    }

    fn parse_response_json(&self, json: &serde_json::Value) -> ApiResponse {
        if self.effective_api_style() == ProviderApiStyle::OpenAiResponses {
            return Self::parse_responses_response_json(json);
        }
        let choice = json["choices"].as_array().and_then(|arr| arr.first());
        let message = choice.and_then(|c| c["message"].as_object());

        let content = message
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string();

        let stop_reason = choice
            .and_then(|c| c["finish_reason"].as_str())
            .unwrap_or("unknown")
            .to_string();

        let mut tool_calls = Vec::new();
        if let Some(tool_calls_arr) = message
            .and_then(|m| m.get("tool_calls"))
            .and_then(|t| t.as_array())
        {
            for tc in tool_calls_arr {
                let id = tc["id"].as_str().unwrap_or("").to_string();
                let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
                let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                let input = serde_json::from_str(args_str)
                    .unwrap_or_else(|_| serde_json::json!({"raw": args_str}));
                if !id.is_empty() && !name.is_empty() {
                    tool_calls.push(ToolCall { id, name, input });
                }
            }
        }

        let usage = Self::parse_usage(&json["usage"]);

        // Reasoning models on this wire format return their chain of thought
        // in `reasoning_content` (some endpoints spell it `reasoning`). It is
        // provider state, not visible answer text.
        let thinking = message
            .and_then(|m| {
                m.get("reasoning_content")
                    .or_else(|| m.get("reasoning"))
                    .and_then(|value| value.as_str())
            })
            .filter(|text| !text.is_empty())
            .map(|text| ThinkingBlock {
                thinking: text.to_string(),
                signature: String::new(),
            });

        ApiResponse {
            content,
            tool_calls,
            usage,
            stop_reason,
            thinking,
            server_blocks: Vec::new(),
        }
    }

    fn parse_responses_response_json(json: &serde_json::Value) -> ApiResponse {
        let mut content = String::new();
        let mut tool_calls = Vec::new();

        if let Some(items) = json["output"].as_array() {
            for item in items {
                match item["type"].as_str() {
                    Some("message") => {
                        if let Some(content_items) = item["content"].as_array() {
                            for block in content_items {
                                if let Some(text) = block["text"].as_str() {
                                    content.push_str(text);
                                }
                            }
                        }
                    }
                    Some("function_call") => {
                        let args_str = item["arguments"].as_str().unwrap_or("{}");
                        let input = serde_json::from_str(args_str)
                            .unwrap_or_else(|_| serde_json::json!({"raw": args_str}));
                        tool_calls.push(ToolCall {
                            id: item["call_id"]
                                .as_str()
                                .or_else(|| item["id"].as_str())
                                .unwrap_or_default()
                                .to_string(),
                            name: item["name"].as_str().unwrap_or_default().to_string(),
                            input,
                        });
                    }
                    _ => {}
                }
            }
        }

        let usage = crate::types::UsageSummary {
            input_tokens: usize::try_from(json["usage"]["input_tokens"].as_u64().unwrap_or(0))
                .unwrap_or(usize::MAX),
            output_tokens: usize::try_from(json["usage"]["output_tokens"].as_u64().unwrap_or(0))
                .unwrap_or(usize::MAX),
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };

        ApiResponse {
            content,
            tool_calls,
            usage,
            stop_reason: json["status"].as_str().unwrap_or("completed").to_string(),
            thinking: None,
            server_blocks: Vec::new(),
        }
    }

    fn response_to_stream_events(resp: ApiResponse) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        if let Some(block) = resp.thinking {
            if !block.thinking.is_empty() {
                events.push(StreamEvent::ThinkingDelta(block.thinking));
            }
            if !block.signature.is_empty() {
                events.push(StreamEvent::SignatureDelta(block.signature));
            }
        }
        if !resp.content.is_empty() {
            events.push(StreamEvent::TextDelta(resp.content));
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
        events.push(StreamEvent::StreamEnd);
        events
    }

    fn request_url(&self) -> String {
        let path = match self.effective_api_style() {
            ProviderApiStyle::OpenAiResponses => "/v1/responses",
            _ => "/v1/chat/completions",
        };
        format!(
            "{}{}",
            self.base_url.strip_suffix('/').unwrap_or(&self.base_url),
            path
        )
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
}

#[async_trait]
impl Provider for OpenAiCompatibleProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> ProviderCapabilities {
        let mut capabilities = self.resolved_profile().capabilities;
        capabilities.vision = self.is_openai_api();
        capabilities
    }

    fn with_request_context(&self, context: RequestContext) -> Box<dyn Provider> {
        let mut cloned = self.clone();
        cloned.request_context = Some(context);
        Box::new(cloned)
    }

    async fn create_message(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, ProviderError> {
        let url = self.request_url();
        let request_id = Uuid::new_v4().to_string();
        let capabilities = self.capabilities();
        let tool_fallback = !tools.is_empty() && !capabilities.tool_use;
        self.log_request_start(
            &request_id,
            &self.resolve_model_inner(model),
            false,
            if capabilities.tool_use {
                tools.len()
            } else {
                0
            },
            tool_fallback,
        );
        let body = self.build_request_body(
            system,
            messages,
            model,
            max_tokens,
            if capabilities.tool_use { tools } else { &[] },
            &request_id,
            false,
        );

        self.with_retry(|| async {
            let req = self
                .client
                .post(&url)
                .header("content-type", "application/json")
                .header("Authorization", format!("Bearer {}", self.api_key));
            let req = self.apply_standard_headers(req, &request_id);

            let resp = req.json(&body).send().await.map_err(ApiError::from)?;
            let status = resp.status().as_u16();
            let server_request_id = resp
                .headers()
                .get("x-request-id")
                .or_else(|| resp.headers().get("request-id"))
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);

            if status >= 400 {
                let err_text = resp.text().await.unwrap_or_default();
                let err_text = Self::format_error_message(
                    &request_id,
                    server_request_id.as_deref(),
                    &err_text,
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
            tracing::info!(
                provider = self.name(),
                profile = self.resolved_profile().name,
                request_id = %request_id,
                status,
                server_request_id = server_request_id.as_deref().unwrap_or(""),
                tool_fallback,
                "provider response received"
            );
            Ok(self.parse_response_json(&json))
        })
        .await
        .map_err(|e| classify_api_error(self.name(), &e))
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[crate::tool_executor::ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        let provider = self.clone();
        let system = system.to_string();
        let messages = messages.to_vec();
        let model = model.clone();
        let tools = tools.to_vec();
        Box::pin(async_stream::stream! {
            let url = provider.request_url();
            let request_id = Uuid::new_v4().to_string();
            let capabilities = provider.capabilities();
            let tool_fallback = !tools.is_empty() && !capabilities.tool_use;
            provider.log_request_start(
                &request_id,
                &provider.resolve_model_inner(&model),
                true,
                if capabilities.tool_use { tools.len() } else { 0 },
                tool_fallback,
            );
            let body = provider.build_request_body(
                &system,
                &messages,
                &model,
                max_tokens,
                if capabilities.tool_use { &tools } else { &[] },
                &request_id,
                true,
            );

            let req = provider
                .client
                .post(&url)
                .header("content-type", "application/json")
                .header("Authorization", format!("Bearer {}", provider.api_key));
            let req = provider.apply_standard_headers(req, &request_id);

            let response = req.json(&body).send().await;
            let mut used_fallback = false;

            match response {
                Ok(resp) if resp.status().is_success() => {
                    let server_request_id = resp
                        .headers()
                        .get("x-request-id")
                        .or_else(|| resp.headers().get("request-id"))
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    tracing::info!(
                        provider = provider.name(),
                        profile = provider.resolved_profile().name,
                        request_id = %request_id,
                        status = resp.status().as_u16(),
                        server_request_id = server_request_id.as_deref().unwrap_or(""),
                        tool_fallback,
                        "streaming provider response started"
                    );
                    let stream: Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> =
                        if provider.effective_api_style() == ProviderApiStyle::OpenAiResponses {
                            Box::pin(parse_openai_responses_sse_stream(resp.bytes_stream()))
                        } else {
                            Box::pin(parse_openai_chat_sse_stream(resp.bytes_stream()))
                        };
                    futures::pin_mut!(stream);
                    while let Some(event) = stream.next().await {
                        yield event;
                    }
                }
                Ok(resp) => {
                    // A non-2xx on the stream request is an error, not a
                    // "streaming unsupported" signal: a 400 (bad parameter,
                    // over-length context) or a 401 re-sent the same request
                    // and re-billed it, and a 429 immediately doubled the
                    // pressure on a rate limit. Only a response that says
                    // streaming is not available here (a 4xx whose body
                    // mentions it, or 404/405 on the stream route) may
                    // trigger the non-streaming retry; everything else
                    // surfaces as the error it is, through the shared
                    // triage.
                    let status = resp.status().as_u16();
                    let server_request_id = resp
                        .headers()
                        .get("x-request-id")
                        .or_else(|| resp.headers().get("request-id"))
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let body = resp.text().await.unwrap_or_default();
                    if may_fall_back_to_non_streaming(status, &body) {
                        used_fallback = true;
                        tracing::debug!(
                            provider = provider.name(),
                            profile = provider.resolved_profile().name,
                            request_id = %request_id,
                            status,
                            server_request_id = server_request_id.as_deref().unwrap_or(""),
                            fallback_reason = "streaming_start_failed",
                            "falling back to non-streaming OpenAI-compatible request"
                        );
                    } else {
                        yield StreamEvent::Error(ApiError::Response {
                            status,
                            message: body,
                        });
                        yield StreamEvent::StreamEnd;
                    }
                }
                Err(err) => {
                    used_fallback = true;
                    tracing::debug!(
                        provider = provider.name(),
                        profile = provider.resolved_profile().name,
                        request_id = %request_id,
                        fallback_reason = "streaming_transport_failed",
                        error = %err,
                        "falling back to non-streaming OpenAI-compatible request"
                    );
                }
            }

            if used_fallback {
                match provider
                    .create_message(&system, &messages, &model, max_tokens, &tools)
                    .await
                {
                    Ok(resp) => {
                        for event in Self::response_to_stream_events(resp) {
                            yield event;
                        }
                    }
                    Err(err) => {
                        yield StreamEvent::Error(crate::provider::provider_error_to_api(err));
                        yield StreamEvent::StreamEnd;
                    }
                }
            }
        })
    }

    fn resolve_model(&self, model: &ModelId) -> String {
        self.resolve_model_inner(model)
    }

    fn supports_model(&self, _model: &ModelId) -> bool {
        true
    }

    fn clone_box(&self) -> Box<dyn Provider> {
        Box::new(self.clone())
    }
}

/// Convert Anthropic wire messages into OpenAI chat-completions messages.
///
/// `Provider::create_message` carries Anthropic-shaped JSON — `tool_use` and
/// `tool_result` content blocks. OpenAI-compatible endpoints understand none
/// of that: an assistant turn is `tool_calls`, and each result is its own
/// `role: "tool"` message paired by `tool_call_id`. Without this conversion a
/// second tool round is rejected or silently answered without the result.
///
/// The mapping:
/// - text blocks → the message's `content` string
/// - `tool_use` blocks → `tool_calls` entries with stringified `arguments`
/// - `tool_result` blocks → one `role: "tool"` message each; a user message
///   that carried several results becomes several messages
/// - image blocks → `image_url` parts on a user message
/// - thinking blocks → dropped (OpenAI has no place for them)
fn anthropic_to_chat(messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = Vec::new();
    // Text and images that shared a message with tool results cannot ride
    // along with a `role: "tool"` message; they follow it as a user turn.
    let mut trailing: Vec<serde_json::Value> = Vec::new();

    for message in messages {
        let role = message["role"].as_str().unwrap_or("user");
        let Some(blocks) = message["content"].as_array() else {
            let content = &message["content"];
            out.push(serde_json::json!({
                "role": role,
                "content": match content {
                    serde_json::Value::String(text) => text.clone(),
                    serde_json::Value::Null => String::new(),
                    other => other.to_string(),
                },
            }));
            continue;
        };

        let listed_tools = blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("tool_use"))
            .map(|block| {
                serde_json::json!({
                    "id": block["id"],
                    "type": "function",
                    "function": {
                        "name": block["name"],
                        "arguments": block["input"].to_string(),
                    }
                })
            })
            .collect::<Vec<_>>();

        let text = blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("text"))
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("");

        if role == "assistant" {
            if text.is_empty() && listed_tools.is_empty() {
                // An assistant message with neither is rejected by the chat
                // completions API, and carries nothing anyway.
                continue;
            }
            let mut turn = serde_json::Map::new();
            turn.insert("role".into(), "assistant".into());
            turn.insert(
                "content".into(),
                if text.is_empty() {
                    serde_json::Value::Null
                } else {
                    text.into()
                },
            );
            if !listed_tools.is_empty() {
                turn.insert("tool_calls".into(), listed_tools.into());
            }
            out.push(serde_json::Value::Object(turn));
            continue;
        }

        let results: Vec<&serde_json::Value> = blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("tool_result"))
            .collect();
        for result in &results {
            out.push(serde_json::json!({
                "role": "tool",
                "tool_call_id": result["tool_use_id"],
                "content": render_text_content(&result["content"]),
            }));
            trailing.extend(image_parts(&result["content"]));
        }
        if !text.is_empty() {
            trailing.insert(0, serde_json::json!({"type": "text", "text": text}));
        }
        trailing.extend(image_parts(&message["content"]));
        if !trailing.is_empty() {
            out.push(serde_json::json!({
                "role": "user",
                "content": std::mem::take(&mut trailing),
            }));
        }
    }
    out
}

/// Convert Anthropic wire messages into OpenAI Responses API `input` items.
///
/// Same problem, different shape: a tool call is a `function_call` item and
/// its result is a `function_call_output` item, not text. Rendering the call
/// as prose (the old behaviour) loses the call/result pairing, so the model
/// cannot tell which output answers which call.
fn anthropic_to_responses(messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();

    for message in messages {
        let role = message["role"].as_str().unwrap_or("user");
        let Some(blocks) = message["content"].as_array() else {
            let text_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            out.push(serde_json::json!({
                "role": role,
                "content": [{"type": text_type, "text": message["content"].as_str().unwrap_or_default()}],
            }));
            continue;
        };

        let text = blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("text"))
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("");

        if role == "assistant" {
            if !text.is_empty() {
                out.push(serde_json::json!({
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": text}],
                }));
            }
            for block in blocks
                .iter()
                .filter(|block| block["type"].as_str() == Some("tool_use"))
            {
                out.push(serde_json::json!({
                    "type": "function_call",
                    "call_id": block["id"],
                    "name": block["name"],
                    "arguments": block["input"].to_string(),
                }));
            }
            continue;
        }

        for block in blocks {
            if block["type"].as_str() == Some("tool_result") {
                out.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": block["tool_use_id"],
                    "output": render_text_content(&block["content"]),
                }));
            }
        }

        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(serde_json::json!({"type": "input_text", "text": text}));
        }
        content.extend(image_parts(&message["content"]));
        if !content.is_empty() {
            out.push(serde_json::json!({"role": "user", "content": content}));
        }
    }
    out
}

/// Render a tool result's `content` (a string, or an array of blocks) as text.
fn render_text_content(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("text"))
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Anthropic `image` blocks as OpenAI `image_url` parts.
fn image_parts(content: &serde_json::Value) -> Vec<serde_json::Value> {
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block["type"].as_str() == Some("image"))
                .map(|block| {
                    let media_type = block["source"]["media_type"]
                        .as_str()
                        .unwrap_or("image/png");
                    let data = block["source"]["data"].as_str().unwrap_or_default();
                    serde_json::json!({
                        "type": "image_url",
                        "image_url": {"url": format!("data:{media_type};base64,{data}")},
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Default)]
struct OpenAiSseState {
    tool_calls: HashMap<usize, OpenAiToolCallState>,
}

#[derive(Debug, Default)]
struct OpenAiToolCallState {
    id: Option<String>,
    name: Option<String>,
    buffered_arguments: String,
    start_emitted: bool,
}

/// Whether a non-success status on the streaming request may trigger the
/// non-streaming retry.
///
/// A non-2xx is an error, not a "streaming unsupported" signal: a 400 (bad
/// parameter, over-length context) or a 401 re-sent the same request and
/// re-billed it, and a 429 immediately doubled the pressure on a rate
/// limit. Only a response that says streaming is not available here — a
/// 404/405 on the stream route, or a 4xx whose body mentions it — may
/// trigger the fallback; everything else surfaces as the error it is,
/// through the shared triage.
#[must_use]
fn may_fall_back_to_non_streaming(status: u16, body: &str) -> bool {
    matches!(status, 404 | 405)
        || ((400..=499).contains(&status) && body.to_ascii_lowercase().contains("stream"))
}

fn parse_openai_chat_sse_stream(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
) -> impl futures::Stream<Item = StreamEvent> + Send + 'static {
    use crate::stream_utils::Utf8ChunkDecoder;

    async_stream::stream! {
        let mut inner = Box::pin(stream);
        let mut buffer = String::new();
        let mut state = OpenAiSseState::default();
        let mut decoder = Utf8ChunkDecoder::new();

        loop {
            if let Some(pos) = crate::stream_utils::find_sse_message_boundary(&buffer) {
                let message = buffer[..pos].to_string();
                buffer.drain(..=pos);
                for event in parse_openai_chat_sse_message(&message, &mut state) {
                    yield event;
                }
                continue;
            }

            match inner.next().await {
                Some(Ok(chunk)) => {
                    // Incremental decode: incomplete trailing multibyte
                    // sequences are held back instead of becoming U+FFFD.
                    buffer.push_str(&decoder.push(&chunk));
                }
                Some(Err(err)) => {
                    buffer.push_str(&decoder.finish());
                    yield StreamEvent::Error(ApiError::from(err));
                    break;
                }
                None => {
                    buffer.push_str(&decoder.finish());
                    break;
                }
            }
        }

        for event in finish_openai_chat_tool_calls(&mut state) {
            yield event;
        }
        yield StreamEvent::StreamEnd;
    }
}

fn parse_openai_chat_sse_message(message: &str, state: &mut OpenAiSseState) -> Vec<StreamEvent> {
    let payload = message
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    if payload.is_empty() || payload == "[DONE]" {
        return Vec::new();
    }

    let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
        return Vec::new();
    };

    let mut events = Vec::new();
    // A chunk may carry a top-level `error` object instead of choices — how
    // gateways report an in-stream failure. Ignoring it made the half answer
    // a finished turn; the engine's retry and fallback machinery never saw
    // the failure.
    if let Some(error) = value.get("error").filter(|e| e.is_object()) {
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("the provider reported a stream error")
            .to_string();
        let code = error
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .map_or(500, |code| u16::try_from(code).unwrap_or(500));
        events.push(StreamEvent::Error(ApiError::Response {
            status: code,
            message,
        }));
    }
    if let Some(choices) = value.get("choices").and_then(serde_json::Value::as_array) {
        for choice in choices {
            let finish_reason = choice
                .get("finish_reason")
                .or_else(|| {
                    choice
                        .get("delta")
                        .and_then(|delta| delta.get("finish_reason"))
                })
                .and_then(serde_json::Value::as_str)
                .filter(|reason| !reason.is_empty());
            // OpenRouter reports an in-stream failure as
            // `finish_reason: "error"`; the recorded shape was
            // `error_finish`. Both mean failure.
            let error_finish = matches!(finish_reason, Some("error_finish" | "error"));

            if let Some(delta) = choice.get("delta") {
                // Reasoning precedes the visible answer when a model emits
                // both; keep that order within a single chunk.
                if let Some(reasoning) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(serde_json::Value::as_str)
                    && !reasoning.is_empty()
                {
                    events.push(StreamEvent::ThinkingDelta(reasoning.to_string()));
                }
                if let Some(content) = delta.get("content").and_then(serde_json::Value::as_str)
                    && !content.is_empty()
                {
                    if error_finish {
                        // An in-band failure carries the error text in
                        // `content` with `finish_reason: "error_finish"`.
                        // Surface it as an error, not as answer text.
                        events.push(StreamEvent::Error(ApiError::Http(content.to_string())));
                    } else {
                        events.push(StreamEvent::TextDelta(content.to_string()));
                    }
                }
                if let Some(tool_calls) = delta
                    .get("tool_calls")
                    .and_then(serde_json::Value::as_array)
                {
                    for tool_delta in tool_calls {
                        events.extend(handle_openai_chat_tool_delta(tool_delta, state));
                    }
                }
            }

            if let Some(reason) = finish_reason {
                if error_finish {
                    // If the error text arrived in an earlier chunk, still
                    // report a failure so the turn does not end silently.
                    // The in-flight tool calls are NOT closed here: closing
                    // them fabricated a `BlockEnd` that the assembler
                    // completed with an empty `{}` input and may have run.
                    if !events
                        .iter()
                        .any(|event| matches!(event, StreamEvent::Error(_)))
                    {
                        events.push(StreamEvent::Error(ApiError::Http(
                            "the provider ended the stream with an error".into(),
                        )));
                    }
                } else {
                    events.extend(finish_openai_chat_tool_calls(state));
                    events.push(StreamEvent::StopReason(reason.to_string()));
                }
            }
        }
    }

    if let Some(usage) = value.get("usage") {
        events.push(StreamEvent::UsageSummary(
            OpenAiCompatibleProvider::parse_usage(usage),
        ));
    }

    events
}

fn handle_openai_chat_tool_delta(
    tool_delta: &serde_json::Value,
    state: &mut OpenAiSseState,
) -> Vec<StreamEvent> {
    let Some(index) = tool_delta
        .get("index")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
    else {
        return Vec::new();
    };

    let tool_state = state.tool_calls.entry(index).or_default();
    if let Some(id) = tool_delta.get("id").and_then(serde_json::Value::as_str)
        && !id.is_empty()
    {
        tool_state.id = Some(id.to_string());
    }
    if let Some(name) = tool_delta
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(serde_json::Value::as_str)
        && !name.is_empty()
    {
        tool_state.name = Some(name.to_string());
    }

    let mut events = Vec::new();
    if !tool_state.start_emitted
        && let (Some(id), Some(name)) = (tool_state.id.clone(), tool_state.name.clone())
    {
        events.push(StreamEvent::ToolCallBlockStart {
            id: id.clone(),
            name,
        });
        tool_state.start_emitted = true;
        if !tool_state.buffered_arguments.is_empty() {
            events.push(StreamEvent::ToolCallInputDelta {
                id,
                delta: std::mem::take(&mut tool_state.buffered_arguments),
            });
        }
    }

    if let Some(arguments) = tool_delta
        .get("function")
        .and_then(|f| f.get("arguments"))
        .and_then(serde_json::Value::as_str)
        && !arguments.is_empty()
    {
        if tool_state.start_emitted {
            if let Some(id) = tool_state.id.clone() {
                events.push(StreamEvent::ToolCallInputDelta {
                    id,
                    delta: arguments.to_string(),
                });
            }
        } else {
            tool_state.buffered_arguments.push_str(arguments);
        }
    }

    events
}

fn finish_openai_chat_tool_calls(state: &mut OpenAiSseState) -> Vec<StreamEvent> {
    let mut entries: Vec<_> = state.tool_calls.drain().collect();
    entries.sort_by_key(|(index, _)| *index);

    let mut events = Vec::new();
    for (_, mut tool_state) in entries {
        if !tool_state.start_emitted
            && let (Some(id), Some(name)) = (tool_state.id.clone(), tool_state.name.clone())
        {
            events.push(StreamEvent::ToolCallBlockStart {
                id: id.clone(),
                name,
            });
            tool_state.start_emitted = true;
            if !tool_state.buffered_arguments.is_empty() {
                events.push(StreamEvent::ToolCallInputDelta {
                    id: id.clone(),
                    delta: std::mem::take(&mut tool_state.buffered_arguments),
                });
            }
        }

        if tool_state.start_emitted
            && let Some(id) = tool_state.id
        {
            events.push(StreamEvent::ToolCallBlockEnd {
                id,
                input: serde_json::Value::Null,
            });
        }
    }

    events
}

fn parse_openai_responses_sse_stream(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
) -> impl futures::Stream<Item = StreamEvent> + Send + 'static {
    use crate::stream_utils::Utf8ChunkDecoder;

    async_stream::stream! {
        let mut inner = Box::pin(stream);
        let mut buffer = String::new();
        let mut tool_state = std::collections::HashMap::<String, (String, String, bool)>::new();
        let mut decoder = Utf8ChunkDecoder::new();

        loop {
            if let Some(pos) = crate::stream_utils::find_sse_message_boundary(&buffer) {
                let message = buffer[..pos].to_string();
                buffer.drain(..=pos);
                for event in parse_openai_responses_sse_message(&message, &mut tool_state) {
                    yield event;
                }
                continue;
            }

            match inner.next().await {
                Some(Ok(chunk)) => {
                    // Incremental decode: incomplete trailing multibyte
                    // sequences are held back instead of becoming U+FFFD.
                    buffer.push_str(&decoder.push(&chunk));
                }
                Some(Err(err)) => {
                    buffer.push_str(&decoder.finish());
                    yield StreamEvent::Error(ApiError::from(err));
                    break;
                }
                None => {
                    buffer.push_str(&decoder.finish());
                    break;
                }
            }
        }

        for (id, (_, _, started)) in tool_state {
            if started {
                yield StreamEvent::ToolCallBlockEnd {
                    id,
                    input: serde_json::Value::Null,
                };
            }
        }
        yield StreamEvent::StreamEnd;
    }
}

fn parse_openai_responses_sse_message(
    message: &str,
    tool_state: &mut std::collections::HashMap<String, (String, String, bool)>,
) -> Vec<StreamEvent> {
    let payload = message
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    if payload.is_empty() || payload == "[DONE]" {
        return Vec::new();
    }

    let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
        return Vec::new();
    };

    let mut events = Vec::new();
    match value["type"].as_str() {
        Some("response.output_text.delta") => {
            if let Some(delta) = value["delta"].as_str() {
                events.push(StreamEvent::TextDelta(delta.to_string()));
            }
        }
        Some("response.function_call_arguments.delta") => {
            let id = value["item_id"].as_str().unwrap_or_default().to_string();
            let delta = value["delta"].as_str().unwrap_or_default().to_string();
            if let Some((_, buffered, started)) = tool_state.get_mut(&id) {
                buffered.push_str(&delta);
                if *started {
                    events.push(StreamEvent::ToolCallInputDelta { id, delta });
                }
            }
        }
        Some("response.output_item.added") => {
            let item = &value["item"];
            if item["type"].as_str() == Some("function_call") {
                let id = item["call_id"]
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .unwrap_or_default()
                    .to_string();
                let name = item["name"].as_str().unwrap_or_default().to_string();
                tool_state.insert(id.clone(), (name.clone(), String::new(), true));
                // `function_call_arguments.delta` addresses the call by the
                // item id (`fc_…`), not the `call_id` (`call_…`) this table
                // is keyed on. Recording both spellings is what lets the
                // deltas land; without it they were dropped and the input
                // only ever arrived from the final `output_item.done`.
                if let Some(item_id) = item["id"].as_str()
                    && item_id != id
                {
                    tool_state.insert(item_id.to_string(), (name.clone(), String::new(), true));
                }
                events.push(StreamEvent::ToolCallBlockStart { id, name });
            }
        }
        Some("response.output_item.done") => {
            let item = &value["item"];
            if item["type"].as_str() == Some("function_call") {
                let id = item["call_id"]
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .unwrap_or_default()
                    .to_string();
                if let Some((_, buffered, _)) = tool_state.get(&id) {
                    if buffered.is_empty() {
                        let input = item["arguments"]
                            .as_str()
                            .and_then(|args| serde_json::from_str(args).ok())
                            .unwrap_or(serde_json::Value::Null);
                        events.push(StreamEvent::ToolCallBlockEnd {
                            id: id.clone(),
                            input,
                        });
                    } else {
                        events.push(StreamEvent::ToolCallBlockEnd {
                            id: id.clone(),
                            input: serde_json::from_str(buffered)
                                .unwrap_or(serde_json::Value::Null),
                        });
                    }
                }
                tool_state.remove(&id);
            }
        }
        Some("response.completed") => {
            if let Some(usage) = value
                .get("response")
                .and_then(|response| response.get("usage"))
            {
                events.push(StreamEvent::UsageSummary(UsageSummary {
                    input_tokens: usize::try_from(usage["input_tokens"].as_u64().unwrap_or(0))
                        .unwrap_or(usize::MAX),
                    output_tokens: usize::try_from(usage["output_tokens"].as_u64().unwrap_or(0))
                        .unwrap_or(usize::MAX),
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                }));
            }
            if let Some(status) = value
                .get("response")
                .and_then(|response| response.get("status"))
                .and_then(serde_json::Value::as_str)
                && !status.is_empty()
            {
                events.push(StreamEvent::StopReason(status.to_string()));
            }
        }
        Some("response.incomplete") => {
            // `max_output_tokens` is OpenAI's name for what every other
            // surface calls `max_tokens`/`length`; passing it through raw
            // made the engine report a silently truncated answer as
            // complete.
            let reason = value
                .get("response")
                .and_then(|response| response.get("incomplete_details"))
                .and_then(|details| details.get("reason"))
                .and_then(serde_json::Value::as_str)
                .map_or("incomplete", |reason| match reason {
                    "max_output_tokens" => "max_tokens",
                    other => other,
                });
            events.push(StreamEvent::StopReason(reason.to_string()));
        }
        Some("response.failed") => {
            let message = value["response"]["error"]["message"]
                .as_str()
                .unwrap_or("responses stream failed")
                .to_string();
            events.push(StreamEvent::Error(ApiError::Http(message)));
        }
        _ => {}
    }

    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_standard_headers_includes_codape_headers() {
        let provider = OpenAiCompatibleProvider::new("openai", "https://api.openai.com", "k");
        let req = provider.client.post("https://example.com");
        let req = provider.apply_standard_headers(req, "req-42");
        let built = req.build().expect("request build");
        let headers = built.headers();
        assert!(headers.get("User-Agent").is_some());
        assert_eq!(headers.get("X-Codape-Client").unwrap(), "cli");
        assert_eq!(headers.get("X-Codape-Request-Id").unwrap(), "req-42");
    }

    #[test]
    fn openai_compatible_bodies_never_carry_cache_control() {
        let provider = OpenAiCompatibleProvider::new("openai", "https://api.openai.com", "k");
        let tools = [crate::tool_executor::ToolInfo {
            name: "Read".into(),
            description: "read".into(),
            input_schema: serde_json::json!({}),
            kind: crate::tool_executor::ToolKind::Client,
        }];
        let messages = vec![
            serde_json::json!({"role": "user", "content": "earlier"}),
            serde_json::json!({"role": "assistant", "content": "answer"}),
            serde_json::json!({"role": "user", "content": "latest"}),
        ];
        let body = provider.build_chat_request_body(
            "system",
            &messages,
            &ModelId("gpt-4o".into()),
            64,
            &tools,
            "req-1",
            false,
        );
        assert!(
            !body.to_string().contains("cache_control"),
            "OpenAI-compatible providers reject cache_control and cache automatically"
        );
    }

    /// One Anthropic-shaped conversation: a question, an assistant turn that
    /// answers it with a tool call, the tool's result, and the answer.
    /// `tool_use` and `tool_result` blocks are what the engine actually sends.
    fn anthropic_round_trip() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"role": "user", "content": "what time is it in Tokyo?"}),
            serde_json::json!({"role": "assistant", "content": [
                {"type": "text", "text": "Checking."},
                {"type": "tool_use", "id": "call_1", "name": "Bash",
                 "input": {"command": "date -u"}},
            ]}),
            serde_json::json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "09:41 UTC"},
            ]}),
            serde_json::json!({"role": "assistant", "content": "It is 18:41 in Tokyo."}),
        ]
    }

    #[test]
    fn a_tool_round_trip_becomes_chat_completions_shape() {
        let provider = OpenAiCompatibleProvider::new("openai", "https://api.openai.com", "k");
        let body = provider.build_chat_request_body(
            "system",
            &anthropic_round_trip(),
            &ModelId("gpt-4o".into()),
            64,
            &[],
            "req-1",
            false,
        );
        let messages = body["messages"].as_array().expect("messages");

        // system, user, assistant, tool, assistant
        assert_eq!(messages.len(), 5, "{body:#}");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "what time is it in Tokyo?");

        let assistant = &messages[2];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["content"], "Checking.");
        assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
        assert_eq!(assistant["tool_calls"][0]["type"], "function");
        assert_eq!(assistant["tool_calls"][0]["function"]["name"], "Bash");
        // `arguments` is a JSON *string* in this API, not an object.
        assert_eq!(
            assistant["tool_calls"][0]["function"]["arguments"],
            "{\"command\":\"date -u\"}"
        );

        let tool = &messages[3];
        assert_eq!(tool["role"], "tool");
        assert_eq!(tool["tool_call_id"], "call_1");
        assert_eq!(tool["content"], "09:41 UTC");

        assert_eq!(messages[4]["role"], "assistant");
        assert_eq!(messages[4]["content"], "It is 18:41 in Tokyo.");

        // No Anthropic block ever reaches the wire.
        let rendered = body.to_string();
        assert!(!rendered.contains("tool_use"), "{rendered}");
        assert!(!rendered.contains("tool_result"), "{rendered}");
    }

    #[test]
    fn a_tool_round_trip_becomes_responses_shape() {
        let provider = OpenAiCompatibleProvider::new("openai", "https://api.openai.com", "k")
            .with_provider_profile("openai-responses");
        let body = provider.build_request_body(
            "system",
            &anthropic_round_trip(),
            &ModelId("gpt-4o".into()),
            64,
            &[],
            "req-1",
            false,
        );
        let input = body["input"].as_array().expect("input");

        let call = input
            .iter()
            .find(|item| item["type"] == "function_call")
            .expect("a function_call item");
        assert_eq!(call["call_id"], "call_1");
        assert_eq!(call["name"], "Bash");
        assert_eq!(call["arguments"], "{\"command\":\"date -u\"}");

        let output = input
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .expect("a function_call_output item");
        assert_eq!(output["call_id"], "call_1");
        assert_eq!(output["output"], "09:41 UTC");

        // The call/result pairing must survive: a model that only sees
        // "Tool call call_1 Bash {...}" as prose cannot answer it.
        let rendered = body.to_string();
        assert!(!rendered.contains("Tool call "), "{rendered}");
        assert!(!rendered.contains("tool_use"), "{rendered}");
    }

    /// A single user turn that carried two tool results used to be two
    /// `role: "user"` messages; each result now gets its own message so both
    /// calls are answered.
    #[test]
    fn two_results_in_one_turn_become_two_tool_messages() {
        let messages = vec![
            serde_json::json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "a", "name": "Read", "input": {}},
                {"type": "tool_use", "id": "b", "name": "Read", "input": {}},
            ]}),
            serde_json::json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "a", "content": "one"},
                {"type": "tool_result", "tool_use_id": "b", "content": "two"},
            ]}),
        ];
        let converted = anthropic_to_chat(&messages);
        assert_eq!(converted.len(), 3, "{converted:?}");
        assert_eq!(converted[1]["role"], "tool");
        assert_eq!(converted[1]["tool_call_id"], "a");
        assert_eq!(converted[2]["tool_call_id"], "b");
        assert_eq!(converted[0]["tool_calls"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn reasoning_effort_maps_to_the_openai_chat_field() {
        let mut context = RequestContext::default();
        context.set_reasoning_effort(crate::api_client::ReasoningEffort::High);
        let provider = OpenAiCompatibleProvider::new("openai", "https://api.openai.com", "k")
            .with_request_context(context);
        let body = provider.build_chat_request_body(
            "sys",
            &[],
            &ModelId("gpt-4o".into()),
            64,
            &[],
            "req-1",
            false,
        );
        assert_eq!(body["reasoning_effort"], "high");
        assert!(body.get("reasoning").is_none(), "chat uses the flat field");
    }

    #[test]
    fn reasoning_effort_maps_to_the_responses_nested_field() {
        let mut context = RequestContext::default();
        context.set_reasoning_effort(crate::api_client::ReasoningEffort::Low);
        let provider = OpenAiCompatibleProvider::new("openai", "https://api.openai.com", "k")
            .with_provider_profile("openai-responses")
            .with_request_context(context);
        let body = provider.build_responses_request_body(
            "sys",
            &[],
            &ModelId("gpt-4o".into()),
            64,
            &[],
            "req-1",
            false,
        );
        assert_eq!(body["reasoning"]["effort"], "low");
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn the_two_levels_above_high_are_sent_as_high_to_an_openai_endpoint() {
        for level in [
            crate::api_client::ReasoningEffort::XHigh,
            crate::api_client::ReasoningEffort::Max,
        ] {
            let mut context = RequestContext::default();
            context.set_reasoning_effort(level);
            let provider = OpenAiCompatibleProvider::new("openai", "https://api.openai.com", "k")
                .with_request_context(context);
            let body = provider.build_chat_request_body(
                "sys",
                &[],
                &ModelId("gpt-4o".into()),
                64,
                &[],
                "req-1",
                false,
            );
            assert_eq!(
                body["reasoning_effort"], "high",
                "{level} is not on this ladder"
            );
        }
    }

    #[test]
    fn reasoning_effort_is_omitted_for_a_provider_without_an_equivalent() {
        let mut context = RequestContext::default();
        context.set_reasoning_effort(crate::api_client::ReasoningEffort::High);
        // Kimi is OpenAI-shaped but exposes no reasoning-effort control here.
        let provider = OpenAiCompatibleProvider::new("kimi", "https://api.moonshot.cn/v1", "k")
            .with_request_context(context);
        let body = provider.build_chat_request_body(
            "sys",
            &[],
            &ModelId("kimi-k2".into()),
            64,
            &[],
            "req-1",
            false,
        );
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn apply_standard_headers_adds_dashscope_profile_headers() {
        let provider = OpenAiCompatibleProvider::new("openai", "https://example.com", "k")
            .with_provider_profile("dashscope");
        let req = provider.client.post("https://example.com");
        let req = provider.apply_standard_headers(req, "req-42");
        let built = req.build().expect("request build");
        let headers = built.headers();
        assert_eq!(
            headers.get("X-DashScope-UserAgent").unwrap(),
            &OpenAiCompatibleProvider::user_agent()
        );
        assert_eq!(headers.get("X-DashScope-AuthType").unwrap(), "api_key");
        assert_eq!(headers.get("X-DashScope-CacheControl").unwrap(), "enable");
    }

    #[test]
    fn attach_metadata_adds_metadata_object() {
        let provider = OpenAiCompatibleProvider::new("openai", "https://api.openai.com", "k");
        let mut body = serde_json::json!({
            "model": "gpt-4o",
            "messages": []
        });
        provider.attach_metadata(&mut body, "req-99");
        assert!(body.get("metadata").is_some());
    }

    #[test]
    fn parse_openai_chat_sse_message_emits_text_tool_and_usage() {
        let mut state = OpenAiSseState::default();
        let message = format!(
            "data: {}\n\n",
            serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "content": "Hello",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "Read",
                                "arguments": "{\"file\":\"src/"
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            })
        );
        let events = parse_openai_chat_sse_message(&message, &mut state);
        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "Hello"));
        assert!(
            matches!(&events[1], StreamEvent::ToolCallBlockStart { id, name } if id == "call_1" && name == "Read")
        );
        assert!(
            matches!(&events[2], StreamEvent::ToolCallInputDelta { id, delta } if id == "call_1" && delta == "{\"file\":\"src/")
        );

        let finish = format!(
            "data: {}\n\n",
            serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {
                                "arguments": "lib.rs\"}"
                            }
                        }],
                        "finish_reason": "tool_calls"
                    }
                }],
                "usage": {
                    "prompt_tokens": 2,
                    "completion_tokens": 3
                }
            })
        );
        let events = parse_openai_chat_sse_message(&finish, &mut state);
        assert!(
            matches!(&events[0], StreamEvent::ToolCallInputDelta { id, delta } if id == "call_1" && delta == "lib.rs\"}")
        );
        assert!(
            matches!(&events[1], StreamEvent::ToolCallBlockEnd { id, input } if id == "call_1" && input.is_null())
        );
        // finish_reason now also emits a StopReason event after finalization.
        assert!(matches!(&events[2], StreamEvent::StopReason(r) if r == "tool_calls"));
        assert!(
            matches!(&events[3], StreamEvent::UsageSummary(usage) if usage.input_tokens == 2 && usage.output_tokens == 3)
        );
    }

    /// Only "streaming is not available here" may trigger the non-streaming
    /// retry; every other non-2xx is the error it is, so a 400 does not
    /// re-bill the same request and a 429 does not double the limit
    /// pressure.
    #[test]
    fn only_streaming_unsupported_may_fall_back() {
        // A 4xx that names the stream is the documented shape.
        assert!(may_fall_back_to_non_streaming(
            400,
            r#"{"error":{"message":"stream is not supported here"}}"#
        ));
        assert!(may_fall_back_to_non_streaming(404, "not found"));
        assert!(may_fall_back_to_non_streaming(405, "method not allowed"));
        // Everything else is the error itself.
        assert!(!may_fall_back_to_non_streaming(
            400,
            "max_tokens is too large"
        ));
        assert!(!may_fall_back_to_non_streaming(401, "invalid api key"));
        assert!(!may_fall_back_to_non_streaming(429, "rate limited"));
        assert!(!may_fall_back_to_non_streaming(500, "boom"));
    }

    /// A gateway's in-stream failure — a top-level `error` object, the shape
    /// OpenRouter uses — becomes a `StreamEvent::Error` the engine can
    /// retry, not a half answer reported as a finished turn.
    #[test]
    fn parse_openai_chat_sse_message_top_level_error() {
        let mut state = OpenAiSseState::default();
        let message = format!(
            "data: {}\n\n",
            serde_json::json!({"error": {"message": "upstream overloaded", "code": 529}})
        );
        let events = parse_openai_chat_sse_message(&message, &mut state);
        match events.as_slice() {
            [StreamEvent::Error(ApiError::Response { status, message })] => {
                assert_eq!(*status, 529);
                assert_eq!(message, "upstream overloaded");
            }
            other => panic!("expected one Error event, got {other:?}"),
        }
    }

    /// `finish_reason: "error"` is OpenRouter's in-band failure shape. The
    /// in-flight tool call must NOT be closed: closing it fabricated a
    /// `BlockEnd` whose empty input the assembler completed and could have
    /// executed.
    #[test]
    fn parse_openai_chat_sse_message_error_finish_does_not_close_tool_calls() {
        let mut state = OpenAiSseState::default();
        let started = format!(
            "data: {}\n\n",
            serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {"tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "Bash", "arguments": "{\"c\""}
                    }]}
                }]
            })
        );
        let events = parse_openai_chat_sse_message(&started, &mut state);
        assert!(matches!(&events[0], StreamEvent::ToolCallBlockStart { id, .. } if id == "call_1"));

        let failed = format!(
            "data: {}\n\n",
            serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "error"
                }]
            })
        );
        let events = parse_openai_chat_sse_message(&failed, &mut state);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Error(_))),
            "the failure is reported: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::ToolCallBlockEnd { .. })),
            "an in-flight tool call is not fabricated into a completed one: {events:?}"
        );
    }

    /// OpenAI's `max_output_tokens` is the same stop the rest of the system
    /// calls `max_tokens`; passing it through raw reported a truncated
    /// answer as complete.
    #[test]
    fn parse_responses_incomplete_maps_the_truncation_reason() {
        let mut tool_state = std::collections::HashMap::new();
        let message = format!(
            "data: {}\n\n",
            serde_json::json!({
                "type": "response.incomplete",
                "response": {
                    "incomplete_details": {"reason": "max_output_tokens"}
                }
            })
        );
        let events = parse_openai_responses_sse_message(&message, &mut tool_state);
        assert!(matches!(&events[0], StreamEvent::StopReason(r) if r == "max_tokens"));
    }

    /// `function_call_arguments.delta` addresses the call by the item id;
    /// the table is keyed by `call_id`. The mapping records both, so the
    /// deltas land in the buffered input instead of being dropped.
    #[test]
    fn parse_responses_arguments_delta_reaches_the_call() {
        let mut tool_state = std::collections::HashMap::new();
        let added = serde_json::json!({
            "type": "response.output_item.added",
            "item": {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "Read"
            }
        });
        let events = parse_openai_responses_sse_message(
            &format!("data: {}\n\n", serde_json::to_string(&added).unwrap()),
            &mut tool_state,
        );
        assert!(
            matches!(&events[0], StreamEvent::ToolCallBlockStart { id, name } if id == "call_1" && name == "Read")
        );

        let delta = serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_1",
            "delta": "{\"file\":\""
        });
        let events = parse_openai_responses_sse_message(
            &format!("data: {}\n\n", serde_json::to_string(&delta).unwrap()),
            &mut tool_state,
        );
        assert!(
            matches!(&events[0], StreamEvent::ToolCallInputDelta { id, delta } if id == "fc_1" && delta == "{\"file\":\""),
            "the delta keyed by item_id reaches the buffered input: {events:?}"
        );
    }

    #[tokio::test]
    async fn parse_openai_chat_sse_stream_handles_fragmented_chunks() {
        let payload = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hel\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n"
        );
        let chunks: Vec<Result<bytes::Bytes, reqwest::Error>> = payload
            .bytes()
            .map(|b| Ok(bytes::Bytes::from(vec![b])))
            .collect();
        let events: Vec<_> = parse_openai_chat_sse_stream(futures::stream::iter(chunks))
            .collect()
            .await;
        assert!(matches!(&events[0], StreamEvent::TextDelta(delta) if delta == "hel"));
        assert!(matches!(&events[1], StreamEvent::TextDelta(delta) if delta == "lo"));
        assert!(matches!(events.last(), Some(StreamEvent::StreamEnd)));
    }
}
