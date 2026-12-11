//! OAuth discovery: the endpoint and metadata documents a server
//! advertises, the cache that holds them, and the fetches that populate it.
//!
//! Split out of the mcp_auth_tool monolith.

use super::token_store::cache_discovery_record_at;
use super::{TokenEntry, TokenPersistence, ToolError, load_token_entry, load_token_store};

/// One hour is the default when the server sends no usable `max-age`.
const DEFAULT_DISCOVERY_TTL_SECONDS: u64 = 3600;

/// Endpoints advertised by the server's metadata documents.
///
/// Mirrors the fields `codape_mcp::oauth::OAuthDiscovery` carries. The
/// authorization server metadata may come from a different origin than the
/// MCP endpoint, named by the resource's `authorization_servers`.
#[derive(Debug, Default, Clone)]
pub(super) struct DiscoveredEndpoints {
    pub(super) issuer: Option<String>,
    pub(super) authorization_endpoint: Option<String>,
    pub(super) token_endpoint: Option<String>,
    /// RFC 8628 device authorization endpoint, when the server publishes one.
    pub(super) device_authorization_endpoint: Option<String>,
    pub(super) registration_endpoint: Option<String>,
    pub(super) resource: Option<String>,
    pub(super) scopes_supported: Vec<String>,
    pub(super) token_endpoint_auth_methods_supported: Vec<String>,
    pub(super) grant_types_supported: Vec<String>,
    pub(super) code_challenge_methods_supported: Vec<String>,
    pub(super) protected_resource: Option<ProtectedResourceMetadata>,
    pub(super) resource_metadata_url: Option<String>,
    pub(super) resource_metadata_etag: Option<String>,
    /// How long the protected resource document may be cached.
    pub(super) resource_metadata_ttl: u64,
    /// The issuer cache entry, when this result came from a fetch.
    pub(super) issuer_entry: Option<IssuerMetadataEntry>,
}

impl DiscoveredEndpoints {
    /// The RFC 8707 resource indicator to send.
    pub(super) fn resource(&self, server_url: &str) -> String {
        self.resource
            .clone()
            .unwrap_or_else(|| server_url.to_string())
    }

    /// Refuse an authorization flow the server's PKCE policy cannot accept.
    pub(super) fn require_s256(&self, server_url: &str) -> Result<(), ToolError> {
        if self.code_challenge_methods_supported.is_empty()
            || self
                .code_challenge_methods_supported
                .iter()
                .any(|method| method == "S256")
        {
            return Ok(());
        }
        Err(ToolError::InvalidInput {
            message: format!(
                "the authorization server for {server_url} does not support PKCE S256 \
                 (code_challenge_methods_supported = {:?}); refusing to start a flow it \
                 would reject",
                self.code_challenge_methods_supported
            ),
        })
    }

    fn from_entry(entry: &TokenEntry) -> Self {
        Self {
            issuer: entry.issuer.clone(),
            authorization_endpoint: entry.authorization_endpoint.clone(),
            token_endpoint: entry.token_endpoint.clone(),
            device_authorization_endpoint: entry.device_authorization_endpoint.clone(),
            registration_endpoint: entry.registration_endpoint.clone(),
            resource: entry.resource.clone(),
            scopes_supported: entry.scopes_supported.clone(),
            token_endpoint_auth_methods_supported: entry
                .token_endpoint_auth_methods_supported
                .clone(),
            grant_types_supported: entry.grant_types_supported.clone(),
            code_challenge_methods_supported: entry.code_challenge_methods_supported.clone(),
            protected_resource: entry.protected_resource.clone(),
            resource_metadata_url: entry.resource_metadata_url.clone(),
            resource_metadata_etag: entry.resource_metadata_etag.clone(),
            resource_metadata_ttl: 0,
            issuer_entry: None,
        }
    }
}

/// RFC 9728 Protected Resource Metadata (mirrored from `codape_mcp::oauth`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct ProtectedResourceMetadata {
    #[serde(default)]
    pub(super) resource: Option<String>,
    #[serde(default)]
    pub(super) authorization_servers: Vec<String>,
    #[serde(default)]
    pub(super) scopes_supported: Vec<String>,
}

impl ProtectedResourceMetadata {
    fn issuer(&self) -> Option<String> {
        self.authorization_servers
            .first()
            .and_then(|issuer| normalize_issuer(issuer))
    }
}

/// One cached authorization-server document, keyed by normalized issuer.
///
/// Mirrors `codape_mcp::oauth::IssuerMetadataCache`; both crates write the
/// same `issuer_metadata` map in the shared token store.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct IssuerMetadataEntry {
    #[serde(default)]
    pub(super) issuer: Option<String>,
    #[serde(default)]
    pub(super) authorization_endpoint: Option<String>,
    #[serde(default)]
    pub(super) token_endpoint: Option<String>,
    #[serde(default)]
    pub(super) device_authorization_endpoint: Option<String>,
    #[serde(default)]
    pub(super) registration_endpoint: Option<String>,
    #[serde(default)]
    pub(super) scopes_supported: Vec<String>,
    #[serde(default)]
    pub(super) token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default)]
    pub(super) grant_types_supported: Vec<String>,
    #[serde(default)]
    pub(super) code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    pub(super) expires_at: Option<i64>,
    #[serde(default)]
    pub(super) etag: Option<String>,
    #[serde(default)]
    pub(super) source_url: Option<String>,
}

impl IssuerMetadataEntry {
    fn is_fresh(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|expires_at| now < expires_at)
    }

    const fn has_endpoints(&self) -> bool {
        self.authorization_endpoint.is_some() || self.token_endpoint.is_some()
    }

    fn into_discovery(self) -> DiscoveredEndpoints {
        DiscoveredEndpoints {
            issuer: self.issuer,
            authorization_endpoint: self.authorization_endpoint,
            token_endpoint: self.token_endpoint,
            device_authorization_endpoint: self.device_authorization_endpoint,
            registration_endpoint: self.registration_endpoint,
            scopes_supported: self.scopes_supported,
            token_endpoint_auth_methods_supported: self.token_endpoint_auth_methods_supported,
            grant_types_supported: self.grant_types_supported,
            code_challenge_methods_supported: self.code_challenge_methods_supported,
            ..DiscoveredEndpoints::default()
        }
    }
}

/// Pick a client authentication method from what the server advertises.
///
/// Mirrors `codape_mcp::oauth::select_client_auth_method`: basic wins when a
/// secret is available (it keeps the secret out of logs and bodies), `none` is
/// the public-client default, and `None` means no advertised method fits the
/// credentials on hand.
pub(super) fn select_client_auth_method(
    advertised: &[String],
    has_secret: bool,
) -> Option<&'static str> {
    let offers = |method: &str| advertised.is_empty() || advertised.iter().any(|m| m == method);
    if has_secret {
        if offers("client_secret_basic") {
            Some("client_secret_basic")
        } else if offers("client_secret_post") {
            Some("client_secret_post")
        } else {
            None
        }
    } else if offers("none") {
        Some("none")
    } else {
        None
    }
}

/// The RFC 9728 well-known URL: the path is inserted after the well-known
/// segment, not appended to the resource URL.
fn protected_resource_candidate(resource_url: &str) -> Option<String> {
    let normalized = normalize_issuer(resource_url)?;
    let url = url::Url::parse(&normalized).ok()?;
    if !allows_plain_http(&url) {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    let path = url.path().trim_end_matches('/');
    Some(format!(
        "{origin}/.well-known/oauth-protected-resource{path}"
    ))
}

/// Normalize an issuer for discovery and comparison.
///
/// Query and fragment are irrelevant to identity, and a trailing slash is not
/// part of it. The path is kept: `https://id.example/realms/demo` and
/// `https://id.example` are different issuers.
pub(super) fn normalize_issuer(value: &str) -> Option<String> {
    let mut url = url::Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&path);
    let normalized = url.as_str().trim_end_matches('/').to_string();
    (!normalized.is_empty()).then_some(normalized)
}

/// Whether discovery may talk to this URL in plain HTTP.
///
/// HTTPS everywhere, except loopback: a local development server has no
/// certificate to present, and the traffic never leaves the machine.
fn allows_plain_http(url: &url::Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        },
        _ => false,
    }
}

/// The metadata documents to try, in precedence order.
///
/// RFC 8414 inserts `/.well-known/oauth-authorization-server` *before* the
/// issuer's path, while OpenID Connect appends
/// `/.well-known/openid-configuration` *after* it. Origin-level documents are
/// the fallback. Duplicates are removed so an issuer without a path does not
/// probe the same URL twice.
pub(super) fn discovery_candidates(issuer: &str) -> Option<Vec<String>> {
    let normalized = normalize_issuer(issuer)?;
    let url = url::Url::parse(&normalized).ok()?;
    if !allows_plain_http(&url) {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    let path = url.path().trim_end_matches('/');
    let candidates = [
        format!("{origin}/.well-known/oauth-authorization-server{path}"),
        format!("{origin}/.well-known/oauth-authorization-server"),
        format!("{origin}{path}/.well-known/openid-configuration"),
        format!("{origin}/.well-known/openid-configuration"),
    ];

    let mut unique: Vec<String> = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    Some(unique)
}

/// How long a metadata document may be reused, per `Cache-Control`.
///
/// `max-age` wins; without it `Expires` (relative to `Date`) is used. A missing
/// header falls back to one hour. `no-store` and `no-cache` mean "fetch again
/// next time", which is a zero-second TTL.
fn cache_max_age(headers: &reqwest::header::HeaderMap) -> u64 {
    let mut max_age = None;
    if let Some(value) = headers
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
    {
        for directive in value.split(',') {
            let directive = directive.trim();
            if directive.eq_ignore_ascii_case("no-store")
                || directive.eq_ignore_ascii_case("no-cache")
            {
                return 0;
            }
            let Some((name, raw)) = directive.split_once('=') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case("max-age")
                && let Ok(seconds) = raw.trim().trim_matches('"').parse::<u64>()
            {
                max_age = Some(seconds);
            }
        }
    }
    if let Some(seconds) = max_age {
        return seconds;
    }

    let Some(expires) = headers
        .get(reqwest::header::EXPIRES)
        .and_then(|value| value.to_str().ok())
        .and_then(http_date_epoch)
    else {
        return DEFAULT_DISCOVERY_TTL_SECONDS;
    };
    let date = headers
        .get(reqwest::header::DATE)
        .and_then(|value| value.to_str().ok())
        .and_then(http_date_epoch)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    u64::try_from(expires.saturating_sub(date)).unwrap_or(0)
}

/// Parse an HTTP date (RFC 1123 / RFC 850 / asctime shapes).
fn http_date_epoch(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc2822(value)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(value))
        .ok()
        .map(|date| date.timestamp())
}

/// Whether a fetched document describes the issuer we asked about.
///
/// Normalized exact match: a trailing slash or query string does not make a
/// different issuer, but a different host or path does. A document without an
/// `issuer` is accepted for compatibility with servers that publish only
/// endpoint fields.
pub(super) fn issuer_matches(value: &serde_json::Value, requested: &str) -> bool {
    value
        .get("issuer")
        .and_then(|issuer| issuer.as_str())
        .is_none_or(|advertised| normalize_issuer(advertised).as_deref() == Some(requested))
}

/// Fresh discovery metadata already persisted for `server_url`, if any.
///
/// This is the read half of the cache that both `McpAuth` and
/// `codape_mcp::oauth::OAuthManager` share through the token store, so a
/// second sign-in attempt does not re-probe metadata that is still valid. An
/// entry with no recorded issuer predates RFC 9728, so it is re-discovered
/// rather than trusted.
pub(super) fn load_cached_discovery(
    persistence: &TokenPersistence,
    server_url: &str,
) -> Option<DiscoveredEndpoints> {
    let store = load_token_store(persistence).ok()?;
    let entry = store
        .states
        .into_iter()
        .find(|entry| entry.server_url == server_url)?;
    let expires_at = entry.discovery_expires_at?;
    if expires_at <= chrono::Utc::now().timestamp() {
        return None;
    }
    if entry.authorization_endpoint.is_none() && entry.token_endpoint.is_none() {
        return None;
    }
    entry.issuer.as_ref()?;
    Some(DiscoveredEndpoints::from_entry(&entry))
}

/// Fetch the Protected Resource Metadata document, reusing a cached copy and
/// revalidating it with `If-None-Match` when it has an `ETag`.
async fn fetch_protected_resource(
    client: &reqwest::Client,
    server_url: &str,
    persistence: &TokenPersistence,
) -> Option<(ProtectedResourceMetadata, String, Option<String>, u64)> {
    let entry = load_token_entry(persistence, server_url);
    let now = chrono::Utc::now().timestamp();
    if let Some(entry) = &entry
        && let (Some(metadata), Some(expires_at)) = (
            &entry.protected_resource,
            entry.resource_metadata_expires_at,
        )
        && now < expires_at
        && let Some(url) = entry.resource_metadata_url.clone()
    {
        return Some((
            metadata.clone(),
            url,
            entry.resource_metadata_etag.clone(),
            0,
        ));
    }

    let url = protected_resource_candidate(server_url)?;
    let etag = entry.as_ref().and_then(|entry| {
        (entry.resource_metadata_url.as_deref() == Some(url.as_str()))
            .then(|| entry.resource_metadata_etag.clone())
            .flatten()
    });

    let mut request = client.get(&url).header("accept", "application/json");
    if let Some(etag) = etag.as_deref() {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let response = request.send().await.ok()?;
    let status = response.status();
    let max_age = cache_max_age(response.headers());
    let response_etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(String::from)
        .or(etag);
    if status == reqwest::StatusCode::NOT_MODIFIED {
        let entry = entry?;
        let metadata = entry.protected_resource?;
        return Some((metadata, url, response_etag, max_age));
    }
    if !status.is_success() {
        return None;
    }
    let body = response.text().await.ok()?;
    let metadata: ProtectedResourceMetadata = serde_json::from_str(&body).ok()?;
    if metadata.authorization_servers.is_empty() && metadata.resource.is_none() {
        return None;
    }
    Some((metadata, url, response_etag, max_age))
}

/// Fetch the authorization server's metadata, keyed by its normalized issuer.
///
/// Returns the parsed result and the cache entry to persist. A cached entry is
/// reused when fresh, and revalidated with `If-None-Match` otherwise.
async fn fetch_issuer_metadata(
    client: &reqwest::Client,
    issuer: &str,
    cached: Option<&IssuerMetadataEntry>,
) -> Option<(DiscoveredEndpoints, IssuerMetadataEntry)> {
    let now = chrono::Utc::now().timestamp();
    if let Some(cached) = cached
        && cached.is_fresh(now)
        && cached.has_endpoints()
    {
        return Some((cached.clone().into_discovery(), cached.clone()));
    }
    let candidates = discovery_candidates(issuer)?;
    for candidate in candidates {
        let conditional = cached
            .filter(|entry| entry.source_url.as_deref() == Some(candidate.as_str()))
            .and_then(|entry| entry.etag.as_deref());
        let mut request = client.get(&candidate).header("accept", "application/json");
        if let Some(etag) = conditional {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let Ok(response) = request.send().await else {
            continue;
        };
        let status = response.status();
        let max_age = cache_max_age(response.headers());
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(String::from)
            .or_else(|| conditional.map(String::from));
        if status == reqwest::StatusCode::NOT_MODIFIED {
            let Some(cached) = cached else {
                continue;
            };
            let mut entry = cached.clone();
            entry.expires_at = Some(now.saturating_add(i64::try_from(max_age).unwrap_or(i64::MAX)));
            entry.etag = etag;
            entry.source_url = Some(candidate);
            return Some((entry.clone().into_discovery(), entry));
        }
        if !status.is_success() {
            continue;
        }
        let Ok(body) = response.text().await else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) else {
            continue;
        };
        if !issuer_matches(&value, issuer) {
            tracing::debug!(
                candidate = %candidate,
                "Rejecting OAuth metadata for a different issuer"
            );
            continue;
        }
        let authorization_endpoint = value
            .get("authorization_endpoint")
            .and_then(|v| v.as_str())
            .map(String::from);
        let token_endpoint = value
            .get("token_endpoint")
            .and_then(|v| v.as_str())
            .map(String::from);
        if authorization_endpoint.is_none() && token_endpoint.is_none() {
            continue;
        }
        let strings = |field: &str| -> Vec<String> {
            value
                .get(field)
                .and_then(|v| v.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        };
        let entry = IssuerMetadataEntry {
            issuer: value
                .get("issuer")
                .and_then(|v| v.as_str())
                .map(String::from)
                .or_else(|| Some(issuer.to_string())),
            authorization_endpoint,
            token_endpoint,
            device_authorization_endpoint: value
                .get("device_authorization_endpoint")
                .and_then(|v| v.as_str())
                .map(String::from),
            registration_endpoint: value
                .get("registration_endpoint")
                .and_then(|v| v.as_str())
                .map(String::from),
            scopes_supported: strings("scopes_supported"),
            token_endpoint_auth_methods_supported: strings("token_endpoint_auth_methods_supported"),
            grant_types_supported: strings("grant_types_supported"),
            code_challenge_methods_supported: strings("code_challenge_methods_supported"),
            expires_at: Some(now.saturating_add(i64::try_from(max_age).unwrap_or(i64::MAX))),
            etag,
            source_url: Some(candidate),
        };
        return Some((entry.clone().into_discovery(), entry));
    }
    None
}

/// Fetch RFC 9728 resource metadata, then RFC 8414 / OpenID Connect
/// authorization-server metadata, falling back to the conventional paths when
/// nothing usable is published.
///
/// The issuer is the resource's first `authorization_servers` entry when the
/// resource publishes one, otherwise `server_url` normalized (path kept). A
/// fresh cache is returned without a request.
///
/// Discovery is best-effort by design: an MCP server that publishes nothing
/// still works at the conventional paths. Nothing here is fatal except a
/// server that explicitly refuses S256, which [`DiscoveredEndpoints::require_s256`]
/// reports to the caller.
pub(super) async fn discover_endpoints(
    client: &reqwest::Client,
    server_url: &str,
    client_id: &str,
    persistence: &TokenPersistence,
) -> DiscoveredEndpoints {
    if let Some(cached) = load_cached_discovery(persistence, server_url) {
        tracing::debug!(server = %server_url, "Using cached MCP OAuth metadata");
        return cached;
    }

    let Some(normalized) = normalize_issuer(server_url) else {
        return DiscoveredEndpoints::default();
    };

    // 1. RFC 9728: the resource may name an authorization server elsewhere.
    let protected = fetch_protected_resource(client, server_url, persistence).await;
    let (protected_metadata, protected_url, protected_etag, protected_ttl) = match protected {
        Some((metadata, url, etag, ttl)) => (Some(metadata), Some(url), etag, ttl),
        None => (None, None, None, 0),
    };
    let issuer = protected_metadata
        .as_ref()
        .and_then(ProtectedResourceMetadata::issuer)
        .unwrap_or_else(|| normalized.clone());
    let resource = protected_metadata
        .as_ref()
        .and_then(|metadata| metadata.resource.clone())
        .unwrap_or_else(|| server_url.to_string());

    // 2. RFC 8414 / OIDC metadata, cached by normalized issuer.
    let cached_entry = load_token_store(persistence)
        .ok()
        .and_then(|store| store.issuer_metadata.get(&issuer).cloned());
    let Some((mut discovery, issuer_entry)) =
        fetch_issuer_metadata(client, &issuer, cached_entry.as_ref()).await
    else {
        tracing::debug!(
            server = %server_url,
            issuer = %issuer,
            "No authorization server metadata; using the conventional endpoints"
        );
        return DiscoveredEndpoints {
            issuer: Some(issuer),
            resource: Some(resource),
            protected_resource: protected_metadata.clone(),
            resource_metadata_url: protected_url,
            resource_metadata_etag: protected_etag,
            resource_metadata_ttl: protected_ttl,
            scopes_supported: protected_metadata
                .as_ref()
                .map(|metadata| metadata.scopes_supported.clone())
                .unwrap_or_default(),
            ..DiscoveredEndpoints::default()
        };
    };

    // The cache key is the normalized issuer, not the raw document URL.
    discovery.issuer = Some(issuer);
    discovery.resource = Some(resource);
    discovery.protected_resource = protected_metadata;
    discovery.resource_metadata_url = protected_url;
    discovery.resource_metadata_etag = protected_etag;
    discovery.resource_metadata_ttl = protected_ttl;
    if discovery.scopes_supported.is_empty() {
        discovery.scopes_supported = discovery
            .protected_resource
            .as_ref()
            .map(|metadata| metadata.scopes_supported.clone())
            .unwrap_or_default();
    }
    discovery.issuer_entry = Some(issuer_entry);

    tracing::debug!(server = %server_url, "Discovered MCP OAuth endpoints");

    // Best-effort: a cache write must never stop a sign-in.
    let _ = cache_discovery_record_at(persistence, server_url, client_id, &discovery);

    discovery
}
