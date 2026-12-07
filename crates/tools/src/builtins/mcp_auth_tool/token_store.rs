//! The token store shape shared with `codape_mcp::oauth`, and the entry
//! helpers that read and write it.
//!
//! Split out of the mcp_auth_tool monolith.

use super::discovery::{DiscoveredEndpoints, IssuerMetadataEntry, ProtectedResourceMetadata};
use super::discovery::{discovery_candidates, normalize_issuer, select_client_auth_method};
use super::{Path, TokenPersistence};

/// The token store shape shared with `codape_mcp::oauth`.
///
/// Kept here rather than imported because the dependency runs `tools <- mcp`.
/// Every field has a default so a store written by an older version still
/// parses.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct TokenStore {
    #[serde(default)]
    pub(super) states: Vec<TokenEntry>,
    /// Authorization-server metadata keyed by normalized issuer, mirroring
    /// `codape_mcp::oauth`'s `issuer_metadata` map. Two MCP servers behind the
    /// same authorization server share the document.
    #[serde(default)]
    pub(super) issuer_metadata: std::collections::BTreeMap<String, IssuerMetadataEntry>,
}

/// One server's persisted OAuth state.
///
/// This mirrors `codape_mcp::oauth::McpOAuthState` field for field except for
/// `Default`-able ordering; `crates/mcp/tests/mcp_integration.rs` reads a store
/// written here through `OAuthManager`, so a field renamed or retyped on one
/// side breaks a test rather than a sign-in.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct TokenEntry {
    pub(super) server_url: String,
    pub(super) client_id: String,
    #[serde(default)]
    pub(super) client_secret: Option<String>,
    #[serde(default)]
    pub(super) access_token: Option<String>,
    #[serde(default)]
    pub(super) refresh_token: Option<String>,
    #[serde(default)]
    pub(super) expires_at: Option<i64>,
    #[serde(default)]
    pub(super) scopes: Vec<String>,
    #[serde(default)]
    pub(super) token_endpoint: Option<String>,
    #[serde(default)]
    pub(super) authorization_endpoint: Option<String>,
    #[serde(default)]
    pub(super) device_authorization_endpoint: Option<String>,
    #[serde(default)]
    pub(super) scopes_supported: Vec<String>,
    #[serde(default)]
    pub(super) discovery_expires_at: Option<i64>,
    #[serde(default)]
    pub(super) issuer: Option<String>,
    #[serde(default)]
    pub(super) resource: Option<String>,
    #[serde(default)]
    pub(super) protected_resource: Option<ProtectedResourceMetadata>,
    #[serde(default)]
    pub(super) resource_metadata_url: Option<String>,
    #[serde(default)]
    pub(super) resource_metadata_expires_at: Option<i64>,
    #[serde(default)]
    pub(super) resource_metadata_etag: Option<String>,
    #[serde(default)]
    pub(super) registration_endpoint: Option<String>,
    #[serde(default)]
    pub(super) token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    pub(super) token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default)]
    pub(super) grant_types_supported: Vec<String>,
    #[serde(default)]
    pub(super) code_challenge_methods_supported: Vec<String>,
}

impl TokenEntry {
    fn blank(server_url: &str, client_id: &str) -> Self {
        Self {
            server_url: server_url.to_string(),
            client_id: client_id.to_string(),
            client_secret: None,
            access_token: None,
            refresh_token: None,
            expires_at: None,
            scopes: Vec::new(),
            token_endpoint: None,
            authorization_endpoint: None,
            device_authorization_endpoint: None,
            scopes_supported: Vec::new(),
            discovery_expires_at: None,
            issuer: None,
            resource: None,
            protected_resource: None,
            resource_metadata_url: None,
            resource_metadata_expires_at: None,
            resource_metadata_etag: None,
            registration_endpoint: None,
            token_endpoint_auth_method: None,
            token_endpoint_auth_methods_supported: Vec::new(),
            grant_types_supported: Vec::new(),
            code_challenge_methods_supported: Vec::new(),
        }
    }
}

pub(super) fn load_token_store(persistence: &TokenPersistence) -> Result<TokenStore, String> {
    let Some(content) = persistence.load().map_err(|e| format!("read: {e}"))? else {
        return Ok(TokenStore::default());
    };
    serde_json::from_str(&content).map_err(|e| {
        format!(
            "{} is not a readable token store: {e}",
            persistence.path().display()
        )
    })
}

pub(super) fn save_token_store(
    persistence: &TokenPersistence,
    store: &TokenStore,
) -> Result<(), String> {
    let content = serde_json::to_string_pretty(store).map_err(|e| format!("serialize: {e}"))?;
    persistence
        .save(&content)
        .map_err(|e| format!("write: {e}"))
}

/// The persisted entry for one server, if the store has one.
pub(super) fn load_token_entry(
    persistence: &TokenPersistence,
    server_url: &str,
) -> Option<TokenEntry> {
    load_token_store(persistence)
        .ok()?
        .states
        .into_iter()
        .find(|entry| entry.server_url == server_url)
}

/// Borrow the entry for `server_url`, adding a blank one when absent.
pub(super) fn entry_for<'a>(
    store: &'a mut TokenStore,
    server_url: &str,
    client_id: &str,
) -> &'a mut TokenEntry {
    if let Some(index) = store
        .states
        .iter()
        .position(|entry| entry.server_url == server_url)
    {
        &mut store.states[index]
    } else {
        store.states.push(TokenEntry::blank(server_url, client_id));
        store.states.last_mut().expect("an entry was just pushed")
    }
}

/// [`persist_token_at`](super::persist_token_at), also recording the endpoints discovery found.
///
/// Writing them here is what lets a later process refresh without asking the
/// server for its metadata again. `None` leaves whatever was previously
/// recorded — including the conventional-path fallback — in place. Cached
/// `scopes_supported` and the discovery expiry are preserved.
#[allow(clippy::too_many_arguments)]
pub fn persist_token_with_endpoints_at(
    path: &Path,
    server_url: &str,
    client_id: &str,
    access_token: &str,
    expires_in: i64,
    refresh_token: Option<&str>,
    token_endpoint: Option<&str>,
    authorization_endpoint: Option<&str>,
) -> Result<(), String> {
    persist_token_with_endpoints(
        &TokenPersistence::file_only(path),
        server_url,
        client_id,
        access_token,
        expires_in,
        refresh_token,
        token_endpoint,
        authorization_endpoint,
    )
}

#[allow(clippy::too_many_arguments)]
fn persist_token_with_endpoints(
    persistence: &TokenPersistence,
    server_url: &str,
    client_id: &str,
    access_token: &str,
    expires_in: i64,
    refresh_token: Option<&str>,
    token_endpoint: Option<&str>,
    authorization_endpoint: Option<&str>,
) -> Result<(), String> {
    let mut store = load_token_store(persistence)?;
    let expires_at = chrono::Utc::now().timestamp().saturating_add(expires_in);
    let entry = entry_for(&mut store, server_url, client_id);
    entry.client_id = client_id.to_string();
    entry.access_token = Some(access_token.to_string());
    entry.refresh_token = refresh_token.map(String::from);
    entry.expires_at = Some(expires_at);
    if let Some(endpoint) = token_endpoint {
        entry.token_endpoint = Some(endpoint.to_string());
    }
    if let Some(endpoint) = authorization_endpoint {
        entry.authorization_endpoint = Some(endpoint.to_string());
    }
    save_token_store(persistence, &store)
}

/// Persist a completed sign-in together with everything discovery learned.
///
/// This is the write that lets `codape_mcp::oauth` reuse the authorization
/// server, endpoints, client credentials and resource indicator without
/// discovering anything again. Fields discovery did not learn are left as they
/// were rather than erased.
#[allow(clippy::too_many_arguments)]
pub(super) fn persist_authenticated_at(
    persistence: &TokenPersistence,
    server_url: &str,
    client_id: &str,
    client_secret: Option<&str>,
    access_token: &str,
    expires_in: i64,
    refresh_token: Option<&str>,
    discovery: &DiscoveredEndpoints,
) -> Result<(), String> {
    let mut store = load_token_store(persistence)?;
    let now = chrono::Utc::now().timestamp();
    let entry = entry_for(&mut store, server_url, client_id);
    entry.client_id = client_id.to_string();
    entry.client_secret = client_secret.map(String::from);
    entry.access_token = Some(access_token.to_string());
    entry.refresh_token = refresh_token.map(String::from);
    entry.expires_at = Some(now.saturating_add(expires_in));
    record_discovery_fields(entry, discovery, now);
    if let Some(issuer) = &discovery.issuer
        && let Some(cache) = &discovery.issuer_entry
    {
        store.issuer_metadata.insert(issuer.clone(), cache.clone());
    }
    save_token_store(persistence, &store)
}

/// Copy a discovery result into a persisted entry.
fn record_discovery_fields(entry: &mut TokenEntry, discovery: &DiscoveredEndpoints, now: i64) {
    if let Some(issuer) = &discovery.issuer {
        entry.issuer = Some(issuer.clone());
    }
    if let Some(resource) = &discovery.resource {
        entry.resource = Some(resource.clone());
    }
    if let Some(endpoint) = &discovery.authorization_endpoint {
        entry.authorization_endpoint = Some(endpoint.clone());
    }
    if let Some(endpoint) = &discovery.token_endpoint {
        entry.token_endpoint = Some(endpoint.clone());
    }
    if let Some(endpoint) = &discovery.device_authorization_endpoint {
        entry.device_authorization_endpoint = Some(endpoint.clone());
    }
    if let Some(endpoint) = &discovery.registration_endpoint {
        entry.registration_endpoint = Some(endpoint.clone());
    }
    if !discovery.scopes_supported.is_empty() {
        entry
            .scopes_supported
            .clone_from(&discovery.scopes_supported);
    }
    if !discovery.token_endpoint_auth_methods_supported.is_empty() {
        entry
            .token_endpoint_auth_methods_supported
            .clone_from(&discovery.token_endpoint_auth_methods_supported);
        entry.token_endpoint_auth_method = Some(
            select_client_auth_method(
                &entry.token_endpoint_auth_methods_supported,
                entry.client_secret.is_some(),
            )
            .unwrap_or("none")
            .to_string(),
        );
    }
    if !discovery.grant_types_supported.is_empty() {
        entry
            .grant_types_supported
            .clone_from(&discovery.grant_types_supported);
    }
    if !discovery.code_challenge_methods_supported.is_empty() {
        entry
            .code_challenge_methods_supported
            .clone_from(&discovery.code_challenge_methods_supported);
    }
    if let Some(metadata) = &discovery.protected_resource {
        entry.protected_resource = Some(metadata.clone());
    }
    if let Some(url) = &discovery.resource_metadata_url {
        entry.resource_metadata_url = Some(url.clone());
    }
    if let Some(etag) = &discovery.resource_metadata_etag {
        entry.resource_metadata_etag = Some(etag.clone());
    } else if discovery.resource_metadata_url.is_some() {
        entry.resource_metadata_etag = None;
    }
    if discovery.resource_metadata_ttl > 0 {
        entry.resource_metadata_expires_at = Some(
            now.saturating_add(i64::try_from(discovery.resource_metadata_ttl).unwrap_or(i64::MAX)),
        );
    }
    if let Some(cache) = &discovery.issuer_entry
        && let Some(expires_at) = cache.expires_at
    {
        entry.discovery_expires_at = Some(expires_at);
    }
}

/// Write the authorization-server cache entry and the per-server snapshot.
pub(super) fn cache_discovery_record_at(
    persistence: &TokenPersistence,
    server_url: &str,
    client_id: &str,
    discovery: &DiscoveredEndpoints,
) -> Result<(), String> {
    let mut store = load_token_store(persistence)?;
    let now = chrono::Utc::now().timestamp();
    let entry = entry_for(&mut store, server_url, client_id);
    record_discovery_fields(entry, discovery, now);
    if let Some(issuer) = &discovery.issuer
        && let Some(cache) = &discovery.issuer_entry
    {
        store.issuer_metadata.insert(issuer.clone(), cache.clone());
    }
    save_token_store(persistence, &store)
}

/// Cache discovered authorization-server metadata in the token store.
///
/// This writes the same fields `codape_mcp::oauth` reads and records when
/// *it* discovers metadata, plus an expiry derived from `Cache-Control:
/// max-age`. Both halves of MCP OAuth then agree on where to authorize, where
/// to exchange a code or refresh token, and when the document must be fetched
/// again. Existing tokens are preserved; a server not yet registered gets an
/// entry with no credential, which `OAuthManager` accepts.
pub fn cache_discovery_at(
    path: &Path,
    server_url: &str,
    client_id: &str,
    authorization_endpoint: Option<&str>,
    token_endpoint: Option<&str>,
    scopes_supported: &[String],
    expires_in: i64,
) -> Result<(), String> {
    cache_discovery(
        &TokenPersistence::file_only(path),
        server_url,
        client_id,
        authorization_endpoint,
        token_endpoint,
        scopes_supported,
        expires_in,
    )
}

fn cache_discovery(
    persistence: &TokenPersistence,
    server_url: &str,
    client_id: &str,
    authorization_endpoint: Option<&str>,
    token_endpoint: Option<&str>,
    scopes_supported: &[String],
    expires_in: i64,
) -> Result<(), String> {
    let mut store = load_token_store(persistence)?;
    let discovery_expires_at = Some(chrono::Utc::now().timestamp().saturating_add(expires_in));
    let issuer = normalize_issuer(server_url);
    let entry = entry_for(&mut store, server_url, client_id);
    if let Some(issuer) = &issuer {
        entry.issuer = Some(issuer.clone());
    }
    if let Some(endpoint) = authorization_endpoint {
        entry.authorization_endpoint = Some(endpoint.to_string());
    }
    if let Some(endpoint) = token_endpoint {
        entry.token_endpoint = Some(endpoint.to_string());
    }
    entry.scopes_supported = scopes_supported.to_vec();
    entry.discovery_expires_at = discovery_expires_at;
    // The authorization-server cache is keyed by the normalized issuer, the
    // same key `codape_mcp::oauth` uses, so a later discovery from either
    // crate finds it.
    if let Some(issuer) = issuer {
        let cached = store.issuer_metadata.entry(issuer.clone()).or_default();
        cached.issuer = Some(issuer.clone());
        if let Some(endpoint) = authorization_endpoint {
            cached.authorization_endpoint = Some(endpoint.to_string());
        }
        if let Some(endpoint) = token_endpoint {
            cached.token_endpoint = Some(endpoint.to_string());
        }
        if !scopes_supported.is_empty() {
            cached.scopes_supported = scopes_supported.to_vec();
        }
        cached.expires_at = discovery_expires_at;
        if cached.source_url.is_none() {
            cached.source_url =
                discovery_candidates(&issuer).and_then(|candidates| candidates.into_iter().next());
        }
    }
    save_token_store(persistence, &store)
}
