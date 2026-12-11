//! `impl OAuthManager`: token acquisition, refresh and revocation.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{
    DEFAULT_DISCOVERY_TTL_SECONDS, DEFAULT_REDIRECT_URI, IssuerMetadataCache, McpOAuthState,
    OAuthDiscovery, OAuthError, OAuthManager, ProtectedResourceMetadata, ReauthHandler,
    TokenPersistence, TokenStore, discovery_candidates, fetch_discovery, fetch_protected_resource,
    issuer_binding, issuer_scoped_urls, normalize_issuer, parse_www_authenticate,
    protected_resource_candidate, select_client_auth_method,
};

impl OAuthManager {
    /// Create a new OAuth manager backed by the default token location.
    ///
    /// The default location prefers the OS keychain and falls back to
    /// `~/.codape/mcp_tokens.json` with mode `0600`.
    #[must_use]
    pub fn new() -> Self {
        let path = Self::token_path();
        let persistence = TokenPersistence::new(&path);
        Self::with_persistence(path, persistence)
    }

    /// Create a new OAuth manager backed by `path`, in a private file.
    ///
    /// An explicitly named path is never redirected to the keychain: tests and
    /// callers that named a file get that file, and cannot reach the real
    /// developer keychain.
    #[must_use]
    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let persistence = TokenPersistence::file_only(&path);
        Self::with_persistence(path, persistence)
    }

    /// Create a manager backed by an injected persistence layer.
    #[must_use]
    pub fn with_persistence(path: impl Into<PathBuf>, persistence: TokenPersistence) -> Self {
        Self {
            states: Vec::new(),
            issuer_metadata: std::collections::BTreeMap::new(),
            path: path.into(),
            persistence,
            reauth: None,
        }
    }

    /// Load tokens from the default persistence location.
    pub fn load_tokens() -> Result<Self, std::io::Error> {
        let path = Self::token_path();
        let persistence = TokenPersistence::new(&path);
        Self::load_tokens_with(path, &persistence)
    }

    /// Load tokens from `path`, in a private file.
    ///
    /// A missing file is not an error — it just means nothing has signed in yet.
    pub fn load_tokens_from(path: &Path) -> Result<Self, std::io::Error> {
        let persistence = TokenPersistence::file_only(path);
        Self::load_tokens_with(path.to_path_buf(), &persistence)
    }

    fn load_tokens_with(
        path: PathBuf,
        persistence: &TokenPersistence,
    ) -> Result<Self, std::io::Error> {
        let content = persistence.load()?;
        let store = match content {
            Some(content) => serde_json::from_str(&content)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
            None => TokenStore {
                states: Vec::new(),
                issuer_metadata: std::collections::BTreeMap::new(),
            },
        };
        Ok(Self {
            states: store.states,
            issuer_metadata: store.issuer_metadata,
            path,
            persistence: persistence.clone(),
            reauth: None,
        })
    }

    /// Save tokens to the manager's persistence layer.
    pub fn save_tokens(&self) -> Result<(), std::io::Error> {
        let store = TokenStore {
            states: self.states.clone(),
            issuer_metadata: self.issuer_metadata.clone(),
        };
        let content = serde_json::to_string_pretty(&store)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        self.persistence.save(&content)
    }

    /// Save tokens to `path`, in a private file.
    ///
    /// This bypasses the manager's own persistence layer and always writes the
    /// named file.
    pub fn save_tokens_to(&self, path: &Path) -> Result<(), std::io::Error> {
        let store = TokenStore {
            states: self.states.clone(),
            issuer_metadata: self.issuer_metadata.clone(),
        };
        let content = serde_json::to_string_pretty(&store)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        TokenPersistence::file_only(path).save(&content)
    }

    /// Install the sign-in seam consulted after a `401 invalid_token` that no
    /// refresh token can recover.
    ///
    /// The handler is expected to persist the new credential in the same token
    /// store this manager uses. Without one, such a `401` surfaces
    /// [`OAuthError::ReauthRequired`].
    pub fn set_reauth_handler(&mut self, handler: Arc<dyn ReauthHandler>) {
        self.reauth = Some(handler);
    }

    /// Whether a re-authorization handler is installed.
    #[must_use]
    pub fn has_reauth_handler(&self) -> bool {
        self.reauth.is_some()
    }

    /// Re-read the token document after an external sign-in wrote it.
    ///
    /// `McpAuth` (and the CLI handler that drives it) writes through the same
    /// [`TokenPersistence`] this manager uses, but it holds no reference to
    /// this in-memory state. Reloading is what makes the credential visible to
    /// the retried request.
    fn reload_tokens(&mut self) -> std::io::Result<()> {
        let Some(content) = self.persistence.load()? else {
            return Ok(());
        };
        let store: TokenStore = serde_json::from_str(&content)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        self.states = store.states;
        self.issuer_metadata = store.issuer_metadata;
        Ok(())
    }

    /// Default token file path: ~/.codape/mcp_tokens.json
    #[must_use]
    pub fn token_path() -> std::path::PathBuf {
        std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .map_or_else(
                |_| std::path::PathBuf::from(".codape/mcp_tokens.json"),
                |h| {
                    std::path::PathBuf::from(h)
                        .join(".codape")
                        .join("mcp_tokens.json")
                },
            )
    }

    /// Register a server for OAuth.
    pub fn register(&mut self, state: McpOAuthState) {
        self.states.retain(|s| s.server_url != state.server_url);
        self.states.push(state);
    }

    /// Get OAuth state for a server.
    #[must_use]
    pub fn get(&self, server_url: &str) -> Option<&McpOAuthState> {
        self.states.iter().find(|s| s.server_url == server_url)
    }

    /// Get mutable OAuth state.
    #[must_use]
    pub fn get_mut(&mut self, server_url: &str) -> Option<&mut McpOAuthState> {
        self.states.iter_mut().find(|s| s.server_url == server_url)
    }

    /// Check if a server is authenticated.
    #[must_use]
    pub fn is_authenticated(&self, server_url: &str) -> bool {
        self.get(server_url)
            .is_some_and(McpOAuthState::is_authenticated)
    }

    /// List all registered server URLs.
    #[must_use]
    pub fn server_urls(&self) -> Vec<&str> {
        self.states.iter().map(|s| s.server_url.as_str()).collect()
    }

    /// Fetch the server's OAuth metadata and record the endpoints it advertises.
    ///
    /// The issuer is the server URL with its query, fragment and trailing slash
    /// removed; its path is load-bearing. Four documents are tried in order:
    ///
    /// 1. `{origin}/.well-known/oauth-authorization-server{path}` — RFC 8414
    ///    path insertion, the Keycloak/Auth0 shape.
    /// 2. `{origin}/.well-known/oauth-authorization-server` — issuer at origin.
    /// 3. `{path}/.well-known/openid-configuration` — OpenID Connect appends to
    ///    the issuer.
    /// 4. `{origin}/.well-known/openid-configuration` — OpenID Connect at
    ///    origin.
    ///
    /// A document whose `issuer` does not match the normalized issuer is
    /// rejected and the next candidate is tried. A document that omits `issuer`
    /// is accepted only when it was served from the issuer's own well-known URL
    /// (where the URL binds it to that issuer); an origin-level document with
    /// no `issuer` cannot be bound and is rejected. HTTPS is required, except
    /// for loopback hosts (plain HTTP is allowed there for local development).
    ///
    /// Discovered endpoints and `scopes_supported` are written into the state
    /// for `server_url` (created with the conventional client id if the server
    /// has not been registered yet) and persisted together with an expiry
    /// derived from `Cache-Control: max-age` (one hour by default). A cached
    /// document is returned without a request until that expiry.
    ///
    /// Callers that cannot use `Result` — [`OAuthManager::refresh`] — treat a
    /// failure as "no metadata" and fall back to the conventional paths.
    pub async fn discover(
        &mut self,
        server_url: &str,
        client: &reqwest::Client,
    ) -> Result<OAuthDiscovery, OAuthError> {
        if let Some(cached) = self
            .get(server_url)
            .and_then(McpOAuthState::cached_discovery)
        {
            return Ok(cached);
        }

        let normalized = normalize_issuer(server_url).ok_or_else(|| OAuthError::Discovery {
            server_url: server_url.to_string(),
            detail: "the server URL has no usable http(s) issuer".to_string(),
        })?;

        // RFC 9728: the resource may name an authorization server on a
        // different origin. Metadata that cannot be fetched is not fatal: the
        // resource URL is still the conventional issuer, as before.
        let protected = match self
            .protected_resource_metadata(server_url, client, None)
            .await
        {
            Ok(metadata) => Some(metadata),
            Err(error) => {
                tracing::debug!(
                    server = %server_url,
                    "No protected resource metadata; using the MCP URL as the issuer: {error}"
                );
                None
            }
        };
        let issuer = protected
            .as_ref()
            .and_then(ProtectedResourceMetadata::issuer)
            .unwrap_or_else(|| normalized.clone());

        let cached = self.issuer_metadata.get(&issuer).cloned();
        let now = chrono::Utc::now().timestamp();
        let (discovery, cache) = match cached {
            Some(cache) if cache.is_fresh(now) && !cache.to_discovery().is_empty() => {
                (cache.to_discovery(), cache)
            }
            cached => {
                self.fetch_issuer_metadata(&issuer, cached.as_ref(), client)
                    .await?
            }
        };
        let max_age = cache
            .expires_at
            .map_or(DEFAULT_DISCOVERY_TTL_SECONDS, |expires_at| {
                u64::try_from(expires_at.saturating_sub(now)).unwrap_or(0)
            });
        self.issuer_metadata.insert(issuer.clone(), cache);

        if self.get(server_url).is_none() {
            self.register(McpOAuthState::new(server_url, ""));
        }
        let resource_scopes = protected
            .as_ref()
            .map(|metadata| metadata.scopes_supported.clone())
            .unwrap_or_default();
        let resource_indicator = protected
            .as_ref()
            .and_then(|metadata| metadata.resource.clone())
            .unwrap_or_else(|| server_url.to_string());
        {
            let state = self
                .get_mut(server_url)
                .expect("the state was just registered");
            state.issuer = Some(issuer);
            state.resource = Some(resource_indicator);
            state.record_discovery(&discovery, max_age);
            // The resource's own scopes describe what it accepts; prefer them
            // when the authorization server did not publish a list.
            if state.scopes_supported.is_empty() {
                state.scopes_supported = resource_scopes;
            }
        }

        self.ensure_client_registered(server_url, client).await?;
        if let Some(state) = self.get_mut(server_url)
            && !state.has_configured_client_id()
        {
            // Preserve the historical default when the server offers no
            // registration endpoint at all.
            state.client_id = "codape-cli".to_string();
        }

        self.save_tokens().map_err(|source| OAuthError::Store {
            path: self.path.display().to_string(),
            source,
        })?;

        Ok(discovery)
    }

    /// Fetch and cache the authorization server's RFC 8414 / OpenID metadata.
    ///
    /// The cache is keyed by the normalized issuer, so two resources behind the
    /// same authorization server share it. A cached document is revalidated
    /// with `If-None-Match` when it has an `ETag` and is refetched when its
    /// `Cache-Control` / `Expires` lifetime has elapsed.
    async fn fetch_issuer_metadata(
        &self,
        issuer: &str,
        cached: Option<&IssuerMetadataCache>,
        client: &reqwest::Client,
    ) -> Result<(OAuthDiscovery, IssuerMetadataCache), OAuthError> {
        let candidates = discovery_candidates(issuer).map_err(|detail| OAuthError::Discovery {
            server_url: issuer.to_string(),
            detail,
        })?;
        let scoped = issuer_scoped_urls(issuer).map_err(|detail| OAuthError::Discovery {
            server_url: issuer.to_string(),
            detail,
        })?;

        let mut attempts = Vec::new();
        for url in candidates {
            let issuer_scoped = url == scoped[0] || url == scoped[1];
            let conditional = cached
                .filter(|cache| cache.source_url.as_deref() == Some(url.as_str()))
                .and_then(|cache| cache.etag.as_deref());
            match fetch_discovery(client, &url, conditional).await {
                Ok(fetched) if fetched.not_modified => {
                    let Some(cached) = cached else {
                        attempts.push(format!("{url}: 304 without a cached document"));
                        continue;
                    };
                    let mut entry = cached.clone();
                    let ttl = i64::try_from(fetched.max_age).unwrap_or(i64::MAX);
                    entry.expires_at = Some(chrono::Utc::now().timestamp().saturating_add(ttl));
                    entry.etag = fetched.etag;
                    entry.source_url = Some(url);
                    return Ok((entry.to_discovery(), entry));
                }
                Ok(fetched) if fetched.discovery.is_empty() => {
                    attempts.push(format!("{url}: advertised no endpoints"));
                }
                Ok(fetched) => {
                    match issuer_binding(&fetched.discovery, issuer, &url, issuer_scoped) {
                        Ok(()) => {
                            let mut entry = IssuerMetadataCache::default();
                            entry.record(&fetched.discovery, fetched.max_age, fetched.etag, &url);
                            return Ok((fetched.discovery, entry));
                        }
                        Err(reason) => attempts.push(format!("{url}: {reason}")),
                    }
                }
                Err(error) => attempts.push(format!("{url}: {error}")),
            }
        }

        Err(OAuthError::Discovery {
            server_url: issuer.to_string(),
            detail: attempts.join("; "),
        })
    }

    /// Fetch RFC 9728 Protected Resource Metadata for `server_url`.
    ///
    /// `resource_metadata_url` is the value from a `WWW-Authenticate: Bearer`
    /// challenge when the caller has one; otherwise the well-known document at
    /// `{origin}/.well-known/oauth-protected-resource{path}` is used. A fresh
    /// cached document is returned without a request, and an expired one is
    /// revalidated with `If-None-Match` when it has an `ETag`.
    ///
    /// The document is recorded in the state together with its expiry, so a
    /// later sign-in for the same resource does not fetch it again.
    pub async fn protected_resource_metadata(
        &mut self,
        server_url: &str,
        client: &reqwest::Client,
        resource_metadata_url: Option<&str>,
    ) -> Result<ProtectedResourceMetadata, OAuthError> {
        let now = chrono::Utc::now().timestamp();
        let cached = self.get(server_url).cloned();
        if resource_metadata_url.is_none()
            && let Some(state) = &cached
            && let (Some(metadata), Some(expires_at)) = (
                &state.protected_resource,
                state.resource_metadata_expires_at,
            )
            && now < expires_at
        {
            return Ok(metadata.clone());
        }

        let url = match resource_metadata_url {
            Some(url) => url.to_string(),
            None => protected_resource_candidate(server_url).map_err(|detail| {
                OAuthError::Discovery {
                    server_url: server_url.to_string(),
                    detail,
                }
            })?,
        };
        let etag = cached.as_ref().and_then(|state| {
            (state.resource_metadata_url.as_deref() == Some(url.as_str()))
                .then(|| state.resource_metadata_etag.clone())
                .flatten()
        });

        let fetched = fetch_protected_resource(client, &url, etag.as_deref())
            .await
            .map_err(|detail| OAuthError::Discovery {
                server_url: server_url.to_string(),
                detail: format!("{url}: {detail}"),
            })?;

        let metadata = if fetched.not_modified {
            cached
                .as_ref()
                .and_then(|state| state.protected_resource.clone())
                .ok_or_else(|| OAuthError::Discovery {
                    server_url: server_url.to_string(),
                    detail: format!("{url}: 304 without cached protected resource metadata"),
                })?
        } else {
            fetched.metadata
        };
        if metadata.authorization_servers.is_empty() && metadata.resource.is_none() {
            return Err(OAuthError::Discovery {
                server_url: server_url.to_string(),
                detail: format!("{url}: no resource or authorization_servers"),
            });
        }

        if self.get(server_url).is_none() {
            self.register(McpOAuthState::new(server_url, ""));
        }
        let ttl = i64::try_from(fetched.max_age).unwrap_or(i64::MAX);
        if let Some(state) = self.get_mut(server_url) {
            state.protected_resource = Some(metadata.clone());
            state.resource_metadata_url = Some(url);
            state.resource_metadata_expires_at = Some(now.saturating_add(ttl));
            state.resource_metadata_etag = fetched.etag;
            state.resource = Some(
                metadata
                    .resource
                    .clone()
                    .unwrap_or_else(|| server_url.to_string()),
            );
        }
        let _ = self.save_tokens();
        Ok(metadata)
    }

    /// Register a client with the authorization server (RFC 7591) when none is
    /// configured.
    ///
    /// A stored `client_id` means the client is already registered — by a
    /// previous run, by `McpAuth`, or by the operator — and no request is made.
    /// When the server publishes no `registration_endpoint` this is a no-op, so
    /// the caller can keep using a conventional or configured client id.
    ///
    /// The returned `client_id` / `client_secret` are written to the token
    /// store, because a registration that only lives in memory would be lost
    /// before the refresh path needs it.
    pub async fn ensure_client_registered(
        &mut self,
        server_url: &str,
        client: &reqwest::Client,
    ) -> Result<Option<String>, OAuthError> {
        let Some(state) = self.get(server_url) else {
            return Err(OAuthError::UnknownServer {
                server_url: server_url.to_string(),
            });
        };
        if state.has_configured_client_id() {
            return Ok(None);
        }
        let endpoint = state.registration_endpoint.clone().or_else(|| {
            state.issuer.as_ref().and_then(|issuer| {
                self.issuer_metadata
                    .get(issuer)
                    .and_then(|cache| cache.registration_endpoint.clone())
            })
        });
        let Some(endpoint) = endpoint else {
            return Ok(None);
        };

        // Ask for a public client when the server accepts one; otherwise ask
        // for the strongest secret-based method it advertises, so the response
        // carries a secret we can use.
        let advertised = state.token_endpoint_auth_methods_supported.clone();
        let method = if advertised.is_empty() || advertised.iter().any(|method| method == "none") {
            "none"
        } else if advertised
            .iter()
            .any(|method| method == "client_secret_basic")
        {
            "client_secret_basic"
        } else if advertised
            .iter()
            .any(|method| method == "client_secret_post")
        {
            "client_secret_post"
        } else {
            "none"
        };

        let body = serde_json::json!({
            "client_name": "Codape",
            "redirect_uris": [DEFAULT_REDIRECT_URI],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": method,
            "code_challenge_method": "S256",
        });
        let response = client
            .post(&endpoint)
            .header("accept", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|error| OAuthError::Registration {
                endpoint: endpoint.clone(),
                detail: error.to_string(),
            })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| OAuthError::Registration {
                endpoint: endpoint.clone(),
                detail: error.to_string(),
            })?;
        if !status.is_success() {
            return Err(OAuthError::Registration {
                endpoint,
                detail: format!("HTTP {status}: {body}"),
            });
        }
        let payload: serde_json::Value =
            serde_json::from_str(&body).map_err(|error| OAuthError::Registration {
                endpoint: endpoint.clone(),
                detail: format!("invalid JSON: {error}"),
            })?;
        let client_id = payload
            .get("client_id")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| OAuthError::Registration {
                endpoint: endpoint.clone(),
                detail: format!("no client_id in {body}"),
            })?
            .to_string();
        let client_secret = payload
            .get("client_secret")
            .and_then(|value| value.as_str())
            .map(String::from);

        if let Some(state) = self.get_mut(server_url) {
            state.client_id.clone_from(&client_id);
            state.client_secret.clone_from(&client_secret);
            state.token_endpoint_auth_method = Some(
                select_client_auth_method(
                    &state.token_endpoint_auth_methods_supported,
                    client_secret.is_some(),
                )
                .unwrap_or("none")
                .to_string(),
            );
        }
        self.save_tokens().map_err(|source| OAuthError::Store {
            path: self.path.display().to_string(),
            source,
        })?;
        Ok(Some(client_id))
    }

    /// Handle a `401` from the MCP endpoint.
    ///
    /// The rejected access token is cleared, the resource metadata is
    /// re-fetched (using the challenge's `resource_metadata` URL when it names
    /// one), and the refresh token is exchanged **once**. A refresh is not
    /// retried in a loop: if it fails or there is no refresh token, the caller
    /// is told that `McpAuth` has to sign in again.
    ///
    /// A non-`invalid_token` bearer error is not a stale-token problem —
    /// refreshing would not fix `insufficient_scope` — so it is reported
    /// instead of spending the refresh token.
    pub async fn handle_unauthorized(
        &mut self,
        server_url: &str,
        client: &reqwest::Client,
        www_authenticate: Option<&str>,
    ) -> Result<String, OAuthError> {
        self.handle_unauthorized_for(server_url, client, www_authenticate, None)
            .await
    }

    /// [`Self::handle_unauthorized`], aware of which token the rejected
    /// request actually carried.
    ///
    /// Concurrent requests can both fail with the same stale token. The first
    /// one refreshes; when the second reaches the manager, `rejected_token` no
    /// longer matches the stored access token, so the freshly obtained token is
    /// returned instead of clearing it and spending the refresh token again.
    pub async fn handle_unauthorized_for(
        &mut self,
        server_url: &str,
        client: &reqwest::Client,
        www_authenticate: Option<&str>,
        rejected_token: Option<&str>,
    ) -> Result<String, OAuthError> {
        let challenge = www_authenticate
            .map(parse_www_authenticate)
            .unwrap_or_default();
        if let Some(error) = challenge.error.as_deref()
            && error != "invalid_token"
        {
            return Err(OAuthError::ReauthRequired {
                server_url: server_url.to_string(),
                detail: format!("the server rejected the credential with '{error}'"),
            });
        }

        if let Some(rejected) = rejected_token
            && let Some(current) = self
                .get(server_url)
                .and_then(|state| state.access_token.as_deref())
            && current != rejected
        {
            tracing::debug!(
                server = %server_url,
                "another request already replaced the rejected access token; \
                 reusing it instead of refreshing again"
            );
            return Ok(current.to_string());
        }

        let Some(state) = self.get_mut(server_url) else {
            return Err(OAuthError::UnknownServer {
                server_url: server_url.to_string(),
            });
        };
        // The token was rejected; never hand it out again, even if its
        // recorded expiry has not passed.
        state.access_token = None;
        state.expires_at = None;
        let has_refresh_token = state.refresh_token.is_some();
        let resource_metadata_url = challenge.resource_metadata.clone();
        if resource_metadata_url.is_none() {
            // A 401 is a fresh signal; try the well-known document again even
            // if the cached copy has not expired.
            state.resource_metadata_expires_at = None;
        }
        let _ = self.save_tokens();

        // Re-read the resource metadata before refreshing: a 401 is the
        // strongest signal that the server's advertised endpoints may have
        // changed, and the challenge may point at a new document.
        if let Err(error) = self
            .protected_resource_metadata(server_url, client, resource_metadata_url.as_deref())
            .await
        {
            tracing::debug!(
                server = %server_url,
                "Protected resource metadata could not be refreshed after 401: {error}"
            );
        }

        if !has_refresh_token {
            // The server never gave us a refresh token, so the only way back
            // is a fresh authorization. That is delegated to the caller's
            // handler and attempted exactly once; there is no retry loop.
            return self.reauthorize(server_url).await;
        }

        match self.refresh(server_url, client).await {
            Ok(token) => Ok(token),
            Err(error) => Err(OAuthError::ReauthRequired {
                server_url: server_url.to_string(),
                detail: error.to_string(),
            }),
        }
    }

    /// Run the installed [`ReauthHandler`] once and return the token it stored.
    ///
    /// The handler persists through the shared store; this reloads it into the
    /// in-memory manager. If no handler is installed, or it cannot complete, or
    /// it reports success without writing an access token, the result is a
    /// [`OAuthError::ReauthRequired`] naming the reason. The refresh-token path
    /// never reaches this method.
    async fn reauthorize(&mut self, server_url: &str) -> Result<String, OAuthError> {
        let Some(handler) = self.reauth.clone() else {
            return Err(OAuthError::ReauthRequired {
                server_url: server_url.to_string(),
                detail: "no refresh token is stored and no re-authorization handler is \
                         installed"
                    .to_string(),
            });
        };

        handler
            .reauthorize(server_url)
            .await
            .map_err(|detail| OAuthError::ReauthRequired {
                server_url: server_url.to_string(),
                detail: format!("re-authorization did not complete: {detail}"),
            })?;

        self.reload_tokens()
            .map_err(|error| OAuthError::ReauthRequired {
                server_url: server_url.to_string(),
                detail: format!(
                    "re-authorization reported success but the token store could not be \
                     read: {error}"
                ),
            })?;

        self.get(server_url)
            .and_then(|state| state.access_token.clone())
            .ok_or_else(|| OAuthError::ReauthRequired {
                server_url: server_url.to_string(),
                detail: "re-authorization completed but no access token was stored".to_string(),
            })
    }

    /// Trade the stored refresh token for a fresh access token.
    ///
    /// This is a real `grant_type=refresh_token` exchange against the server's
    /// token endpoint, and the result is written back to the token file so a
    /// rotated refresh token survives the process. It fails, rather than
    /// returning the old token, when the server never issued a refresh token —
    /// there is nothing this can do in that case.
    ///
    /// Servers that rotate refresh tokens are handled: a response that carries
    /// a new `refresh_token` replaces the stored one, and a response that omits
    /// it keeps the old one, which is what RFC 6749 §6 says happens.
    pub async fn refresh(
        &mut self,
        server_url: &str,
        client: &reqwest::Client,
    ) -> Result<String, OAuthError> {
        if self.get(server_url).is_none() {
            return Err(OAuthError::UnknownServer {
                server_url: server_url.to_string(),
            });
        }

        // A state that predates discovery (or was written by an older version)
        // has no endpoint recorded, and an expired cache has to be revalidated
        // before it is used to pick an endpoint. Ask once; if the server
        // publishes nothing, `token_endpoint()` keeps the conventional path.
        // A state with no recorded expiry but an explicit endpoint keeps that
        // endpoint: it was configured, not derived from a cache that lapsed.
        let now = chrono::Utc::now().timestamp();
        let needs_discovery = self.get(server_url).is_some_and(|state| {
            state.token_endpoint.is_none()
                || state
                    .discovery_expires_at
                    .is_some_and(|expires_at| now >= expires_at)
        });
        if needs_discovery {
            let _ = self.discover(server_url, client).await;
        }

        let Some(state) = self.get(server_url) else {
            return Err(OAuthError::UnknownServer {
                server_url: server_url.to_string(),
            });
        };
        let Some(refresh_token) = state.refresh_token.clone() else {
            return Err(OAuthError::NoRefreshToken {
                server_url: server_url.to_string(),
            });
        };
        // Refuse to spend a refresh token against a server that says it does
        // not implement that grant; the answer would be `unsupported_grant_type`.
        if let Some(discovery) = state.cached_discovery() {
            discovery.require_refresh_grant(server_url)?;
        }
        let endpoint = state.token_endpoint();
        let client_id = state.client_id.clone();
        let client_secret = state.client_secret.clone();
        let resource = state.resource();
        let auth_method = state
            .token_endpoint_auth_method
            .clone()
            .or_else(|| {
                select_client_auth_method(
                    &state.token_endpoint_auth_methods_supported,
                    client_secret.is_some(),
                )
                .map(str::to_string)
            })
            .unwrap_or_else(|| {
                if client_secret.is_some() {
                    "client_secret_post".to_string()
                } else {
                    "none".to_string()
                }
            });

        let mut form = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh_token),
            ("resource", resource),
        ];
        // `none` is a public client: the id is still sent (harmless and some
        // servers require it), but never a secret.
        if auth_method != "client_secret_basic" {
            form.push(("client_id", client_id.clone()));
        }
        if auth_method == "client_secret_post"
            && let Some(secret) = &client_secret
        {
            form.push(("client_secret", secret.clone()));
        }

        let mut request = client.post(&endpoint);
        if auth_method == "client_secret_basic" {
            request = request.basic_auth(&client_id, client_secret.as_deref());
        }
        let response = request
            .form(&form)
            .send()
            .await
            .map_err(|e| OAuthError::Request(e.to_string()))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| OAuthError::Request(e.to_string()))?;
        if !status.is_success() {
            return Err(OAuthError::Rejected {
                status: status.as_u16(),
                body,
            });
        }

        let payload: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| OAuthError::Response(format!("{e}: {body}")))?;
        let access_token = payload
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| OAuthError::Response(format!("no access_token in {body}")))?
            .to_string();
        let expires_in = payload
            .get("expires_in")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(3600);
        let rotated = payload
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(String::from);

        // Two concurrent sessions used to clobber each other: B's save wrote
        // its in-memory copy of *every* server's state over the file, and
        // A's just-rotated refresh token for server X went back to the
        // stale pre-rotation value. An AS with refresh-token reuse detection
        // then revoked the whole token family. Reload first and merge
        // per-server, so the save carries what is newest.
        if let Ok(fresh) = Self::load_tokens_from(&self.path) {
            for other in fresh.states {
                if other.server_url == server_url {
                    continue;
                }
                if !self
                    .states
                    .iter()
                    .any(|mine| mine.server_url == other.server_url)
                {
                    self.states.push(other);
                }
            }
        }

        let state = self
            .get_mut(server_url)
            .expect("state was found a moment ago and nothing removed it");
        let refresh = rotated.or_else(|| state.refresh_token.clone());
        state.update_tokens(access_token.clone(), refresh, expires_in);

        // A rotated refresh token is worthless to anyone but the next process
        // unless it reaches the file.
        self.save_tokens().map_err(|source| OAuthError::Store {
            path: self.path.display().to_string(),
            source,
        })?;

        Ok(access_token)
    }

    /// The access token to send to `server_url`, refreshing it first if it is
    /// inside the 5-minute expiry window.
    ///
    /// This is the call site for [`McpOAuthState::is_near_expiry`]. Returns
    /// `Ok(None)` when there is no usable token — no state, or an expired one
    /// with no refresh token and no installed [`ReauthHandler`] — so the caller
    /// can connect unauthenticated and let the server reject it, rather than
    /// pretending it has a credential.
    ///
    /// A failed refresh falls back to the current token while that token is
    /// still valid, so a token endpoint that is briefly down does not break a
    /// working session. Once the token has actually expired, the error is
    /// returned.
    ///
    /// A server that issued no refresh token cannot be refreshed. When such a
    /// credential has actually expired, the installed [`ReauthHandler`] is run
    /// once to sign in again, so the seam that keeps a session alive on a `401`
    /// also covers the proactive expiry path instead of requiring a manual
    /// `McpAuth`. With no handler installed the caller is told to send no
    /// credential, and the server's `401` surfaces the honest error.
    pub async fn refresh_if_needed(
        &mut self,
        server_url: &str,
        client: &reqwest::Client,
    ) -> Result<Option<String>, OAuthError> {
        let Some(state) = self.get(server_url) else {
            return Ok(None);
        };

        if !state.is_near_expiry() {
            return Ok(state.access_token.clone());
        }

        let still_valid = state.is_authenticated() && state.access_token.is_some();
        let has_refresh_token = state.refresh_token.is_some();

        if !has_refresh_token {
            if still_valid {
                return Ok(self.get(server_url).and_then(|s| s.access_token.clone()));
            }
            // The credential expired and no refresh token can replace it: the
            // only way back is a fresh authorization. Run the installed handler
            // exactly once; with none installed, send no credential and let the
            // server's 401 report that a sign-in is required.
            if self.reauth.is_some() {
                return self.reauthorize(server_url).await.map(Some);
            }
            return Ok(None);
        }

        match self.refresh(server_url, client).await {
            Ok(token) => Ok(Some(token)),
            Err(error) => {
                if still_valid {
                    Ok(self.get(server_url).and_then(|s| s.access_token.clone()))
                } else {
                    Err(error)
                }
            }
        }
    }
}
