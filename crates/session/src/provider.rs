//! Building the API client a session talks to.
//!
//! Which provider, which key, which effort — resolved once from settings and
//! the environment, then handed to the engine. Both the interactive session
//! and a served one build their client here, so it lives with the host rather
//! than with either of them.

use anyhow::{Result, bail};
use codape_core::api_client::{ApiClient, EffortClient, ReasoningEffort};
use codape_core::provider_config::ProviderConfig;
use codape_core::providers::cloud::{CloudEndpoint, ProviderKind};

/// Accept `--effort low|medium|high|xhigh|max`, rejecting anything else.
///
/// The level is carried into every request context. A provider with no
/// reasoning-effort control omits it and warns, so this checks the spelling
/// of the request rather than promising that every provider honours it. A
/// level the turn's model does not have is stepped down to the highest one
/// it does, so `--effort xhigh` on a 4.6 model means `high` rather than a
/// 400.
pub fn validate_effort(effort: Option<&str>) -> Result<()> {
    if let Some(level) = effort
        && ReasoningEffort::parse(level).is_none()
    {
        bail!("invalid --effort '{level}': expected one of low, medium, high, xhigh, max");
    }
    Ok(())
}

/// Wrap an API client so the chosen reasoning effort rides every request.
///
/// `validate_effort` has already rejected anything unparsable, so an
/// invalid value cannot reach here; `None` covers the unset flag.
pub fn apply_effort(client: Box<dyn ApiClient>, effort: Option<&str>) -> Box<dyn ApiClient> {
    match effort.and_then(ReasoningEffort::parse) {
        Some(effort) => Box::new(EffortClient::new(client, effort)),
        None => client,
    }
}

/// Create an API client from environment variables.
///
/// Uses `ProviderConfig::from_env()` to build a [`ModelRouter`](codape_core::model_router::ModelRouter) that
/// supports multi-provider fallback (Anthropic → OpenAI → Groq → custom).
pub fn try_create_api_client(
    api_key_override: Option<&str>,
    prompt_caching: Option<bool>,
    provider: Option<&codape_config::ProviderSettings>,
) -> Option<Box<dyn ApiClient>> {
    try_create_api_client_with_label(api_key_override, prompt_caching, provider).0
}

/// Create the API client and the name of the provider behind it.
///
/// The label comes from the same configuration the client was built from,
/// so the welcome page cannot name a provider the session is not talking
/// to. Built once, here, rather than re-derived from the environment at
/// draw time.
pub fn try_create_api_client_with_label(
    api_key_override: Option<&str>,
    prompt_caching: Option<bool>,
    provider: Option<&codape_config::ProviderSettings>,
) -> (Option<Box<dyn ApiClient>>, String) {
    let config = ProviderConfig::from_env();
    let label = config.display_label();
    let client = api_client_from_provider_config(
        config,
        api_key_override,
        prompt_caching,
        provider,
        |name| std::env::var(name).ok(),
    );
    (client, label)
}

/// Build an API client from a [`ProviderConfig`], gated on usable
/// credentials.
///
/// Split out from [`try_create_api_client`] so the gate can be
/// tested without mutating process environment variables. A cloud
/// deployment is a provider in its own right: it must not require a
/// first-party Anthropic key when the configured cloud auth style supplies
/// credentials (for example AWS SigV4 variables for Bedrock).
pub fn api_client_from_provider_config(
    mut config: ProviderConfig,
    api_key_override: Option<&str>,
    prompt_caching: Option<bool>,
    provider: Option<&codape_config::ProviderSettings>,
    get_env: impl Fn(&str) -> Option<String>,
) -> Option<Box<dyn ApiClient>> {
    if let Some(key) = api_key_override {
        config.set_anthropic_api_key(key.into());
    }
    // Settings-level endpoint overrides. The base URL is applied after the
    // key so it reaches the endpoint the key created; the project layers
    // are stripped from this block during settings resolution.
    if let Some(provider) = provider {
        if let Some(ref base_url) = provider.base_url {
            config.set_anthropic_base_url(base_url.clone());
        }
        config.request_timeout_secs = provider.request_timeout_secs;
    }
    // The resolved setting rides into the provider config; the core
    // builder combines it with the environment override.
    config.prompt_caching = prompt_caching;
    // Core's transport rejects an empty key before it reaches the cloud
    // auth branch. For AWS SigV4 providers the key is not actually used
    // when AWS credentials are present, so a non-empty sentinel lets the
    // request reach the signer. Other cloud kinds genuinely need a token.
    if let Some(kind) = config.cloud.as_ref().map(|cloud| cloud.kind) {
        let has_key = config
            .anthropic
            .as_ref()
            .is_some_and(|endpoint| !endpoint.api_key.trim().is_empty());
        let aws_credentials = env_non_empty(&get_env, "AWS_ACCESS_KEY_ID")
            && env_non_empty(&get_env, "AWS_SECRET_ACCESS_KEY");
        let uses_sigv4 = matches!(
            kind,
            ProviderKind::Bedrock | ProviderKind::AnthropicAws | ProviderKind::Mantle
        );
        if uses_sigv4 && !has_key && aws_credentials {
            config.set_anthropic_api_key("aws-sigv4".into());
        }
    }
    if !provider_config_is_usable_with(&config, &get_env) {
        return None;
    }
    Some(Box::new(config.build_router()) as Box<dyn ApiClient>)
}

pub fn env_non_empty(get_env: &impl Fn(&str) -> Option<String>, name: &str) -> bool {
    get_env(name).is_some_and(|value| !value.trim().is_empty())
}

/// Whether a provider configuration has credentials the transport can use.
pub fn provider_config_is_usable_with(
    config: &ProviderConfig,
    get_env: &impl Fn(&str) -> Option<String>,
) -> bool {
    let non_empty = |value: &str| !value.trim().is_empty();
    if config
        .anthropic
        .as_ref()
        .is_some_and(|endpoint| non_empty(&endpoint.api_key))
        || config
            .openai
            .as_ref()
            .is_some_and(|endpoint| non_empty(&endpoint.api_key))
        || config
            .groq
            .as_ref()
            .is_some_and(|endpoint| non_empty(&endpoint.api_key))
        || config
            .custom
            .iter()
            .any(|endpoint| non_empty(&endpoint.api_key))
    {
        return true;
    }
    config
        .cloud
        .as_ref()
        .is_some_and(|cloud| cloud_credentials_present_with(cloud, get_env))
}

/// Whether the credentials the cloud transport reads are present.
///
/// AWS-backed providers can authenticate with SigV4 (`AWS_ACCESS_KEY_ID` /
/// `AWS_SECRET_ACCESS_KEY`) or with a bearer key. Vertex, Anthropic on
/// Google Cloud, and Foundry use the API key slot as their token, because
/// that is what the core transport sends. A gateway may be unauthenticated.
pub fn cloud_credentials_present_with(
    cloud: &CloudEndpoint,
    get_env: &impl Fn(&str) -> Option<String>,
) -> bool {
    let present = |name: &str| get_env(name).is_some_and(|value| !value.trim().is_empty());
    let api_key = present("CODAPE_API_KEY")
        || present("CODAPE_AUTH_TOKEN")
        || present("ANTHROPIC_API_KEY")
        || present("ANTHROPIC_AUTH_TOKEN");
    match cloud.kind {
        ProviderKind::Bedrock | ProviderKind::AnthropicAws | ProviderKind::Mantle => {
            api_key || (present("AWS_ACCESS_KEY_ID") && present("AWS_SECRET_ACCESS_KEY"))
        }
        ProviderKind::Vertex | ProviderKind::AnthropicGoogleCloud | ProviderKind::Foundry => {
            api_key
        }
        ProviderKind::Gateway | ProviderKind::FirstParty => true,
    }
}
