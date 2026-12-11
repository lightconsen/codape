//! Session teleportation — share and restore conversation state across directories.
//!
//! Provides `TeleportManager` for:
//! - Saving session snapshots to a target directory
//! - Loading session snapshots when changing working directory
//! - Generating share tokens for cross-machine session sharing
//! - Joining shared sessions by token
//! - Delta sync for merging concurrent session changes

use crate::delta_sync::{StateDelta, compute_delta, compute_revision_hash};
use codape_core::state::SessionState;
use codape_core::types::{Message, UsageSummary};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A portable session snapshot for teleportation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeleportSnapshot {
    /// Session identifier.
    pub session_id: String,
    /// Optional session title.
    pub title: Option<String>,
    /// Conversation messages.
    pub messages: Vec<Message>,
    /// Token usage summary.
    pub usage: UsageSummary,
    /// Cumulative cost in USD, when a price is known for every model used.
    ///
    /// `None` means the snapshot has no honest price, not that the session
    /// was free. `#[serde(default)]` reads a snapshot written before this was
    /// optional as `None` — the truth about a record that never said which it
    /// was.
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// ISO 8601 creation timestamp.
    pub created_at: String,
    /// Working directory at save time.
    pub cwd: String,
    /// Revision hash of this snapshot (for delta sync).
    pub revision: String,
}

impl TeleportSnapshot {
    /// Create a snapshot from a `SessionState`.
    #[must_use]
    pub fn from_session(state: &SessionState) -> Self {
        let state_map = Self::to_state_map(state);
        Self {
            session_id: state.session_id.to_string(),
            title: state.title.clone(),
            messages: state.messages.clone(),
            usage: state.usage,
            cost_usd: state.cost_usd,
            created_at: state.created_at.to_rfc3339(),
            cwd: state.cwd.to_string_lossy().to_string(),
            revision: compute_revision_hash(&state_map),
        }
    }

    /// Convert this snapshot back into a `SessionState`.
    ///
    /// The returned state will have a new `session_id` and `created_at`
    /// if deserialization fails for those fields.
    #[must_use]
    pub fn to_session_state(&self) -> SessionState {
        let mut state = SessionState::new(PathBuf::from(&self.cwd));
        if let Ok(id) = self.session_id.parse() {
            state.session_id = id;
        }
        state.title.clone_from(&self.title);
        state.messages.clone_from(&self.messages);
        state.usage = self.usage;
        state.cost_usd = self.cost_usd;
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&self.created_at) {
            state.created_at = dt.with_timezone(&chrono::Utc);
        }
        state
    }

    /// Convert a `SessionState` into a flat key-value map for delta computation.
    fn to_state_map(state: &SessionState) -> HashMap<String, String> {
        let mut map = HashMap::new();
        map.insert("session_id".into(), state.session_id.to_string());
        map.insert("title".into(), state.title.clone().unwrap_or_default());
        // An unknown price has to hash differently from a known zero, or a
        // snapshot that learned it has no honest cost would share a revision
        // with one that genuinely spent nothing.
        map.insert(
            "cost_usd".into(),
            state
                .cost_usd
                .map_or_else(String::new, |cost| cost.to_string()),
        );
        map.insert("created_at".into(), state.created_at.to_rfc3339());
        map.insert("cwd".into(), state.cwd.to_string_lossy().to_string());
        map.insert("usage_input".into(), state.usage.input_tokens.to_string());
        map.insert("usage_output".into(), state.usage.output_tokens.to_string());
        map.insert(
            "usage_cache_read".into(),
            state.usage.cache_read_tokens.to_string(),
        );
        map.insert(
            "usage_cache_creation".into(),
            state.usage.cache_creation_tokens.to_string(),
        );
        for (i, msg) in state.messages.iter().enumerate() {
            if let Ok(json) = serde_json::to_string(msg) {
                map.insert(format!("msg_{i}"), json);
            }
        }
        map
    }

    /// Compute a `StateDelta` from `old` to `self`.
    #[must_use]
    pub fn delta_from(&self, old: &Self) -> StateDelta {
        let old_state = Self::to_state_map(&old.to_session_state());
        let new_state = Self::to_state_map(&self.to_session_state());
        compute_delta(&old.revision, &old_state, &new_state)
    }
}

/// Errors from teleport operations.
#[derive(Debug, thiserror::Error)]
pub enum TeleportError {
    /// I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Serialization failure.
    #[error("serialization error: {0}")]
    Serialize(String),
    /// Deserialization failure.
    #[error("deserialization error: {0}")]
    Deserialize(String),
    /// Shared session not found.
    #[error("shared session not found: {0}")]
    SessionNotFound(String),
    /// Invalid token.
    #[error("invalid share token: {0}")]
    InvalidToken(String),
    /// The rendezvous service refused or could not be reached.
    #[error("teleport service: {0}")]
    Service(String),
}

/// The service's own explanation for a failed request, best effort.
///
/// A status alone makes "your token was not accepted" and "the service is
/// unreachable from here" look identical, which is exactly the confusion this
/// client used to hide behind ` joining failed (401 Unauthorized)`.
async fn failure_reason(response: reqwest::Response) -> String {
    let status = response.status();
    match response.text().await {
        Ok(body) => {
            let reason = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|value| {
                    value
                        .get("error")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                .or_else(|| {
                    let trimmed = body.trim().to_string();
                    (!trimmed.is_empty()).then_some(trimmed)
                });
            match reason {
                Some(reason) => format!("{status}: {reason}"),
                None => status.to_string(),
            }
        }
        Err(_) => status.to_string(),
    }
}

/// One share as `list` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareSummary {
    /// The token another machine joins with.
    pub token: String,
    /// The shared session, when the service knows it (the local directory
    /// layout encodes only the token).
    pub session_id: Option<String>,
    /// When it was shared, when the service reports it.
    pub created_at: Option<String>,
}

/// The rendezvous service that lets two machines meet.
///
/// Without one, `share_session` writes a snapshot into a local directory and
/// the token is only meaningful on this machine. With one, the snapshot is
/// uploaded under a token the service generates, and any machine pointed at
/// the same service can join it.
#[derive(Debug, Clone)]
pub struct TeleportRendezvous {
    base_url: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl TeleportRendezvous {
    /// The environment variable that configures a rendezvous service.
    pub const ENV: &'static str = "CODAPE_TELEPORT_URL";

    /// The environment variable naming *this client's* token, for a service
    /// started with tokens of its own.
    pub const TOKEN_ENV: &'static str = "CODAPE_TELEPORT_TOKEN";

    /// The variable a rendezvous service is configured from, read here as the
    /// fallback source of a client token.
    ///
    /// Spelled out rather than imported because `codape-server` is a dev
    /// dependency of this crate — a test asserts the two constants stay equal, so
    /// the duplication cannot rot silently.
    pub const KEYS_ENV: &'static str = "CODAPE_API_KEYS";

    /// Point at a rendezvous service, anonymously.
    ///
    /// Works against a service that has no tokens configured — which is the only
    /// shape such a service may take off loopback. Reach for
    /// [`with_token`](Self::with_token) or [`from_env`](Self::from_env) when the
    /// deployment sets service tokens (`CODAPE_API_KEYS` on the service), or every
    /// request comes back `401`.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token: None,
            client: reqwest::Client::new(),
        }
    }

    /// Present `token` as `Authorization: Bearer` on every request.
    #[must_use]
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        self.token = (!token.trim().is_empty()).then_some(token);
        self
    }

    /// The service configured in [`Self::ENV`], when one is.
    ///
    /// The token is resolved by [`resolve_token`](Self::resolve_token): an explicit
    /// [`Self::TOKEN_ENV`] wins, else the first entry of the service token list —
    /// the same source the service itself is configured from, so a deployment that
    /// sets one variable works from either side.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let base_url = std::env::var(Self::ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())?;
        let token = Self::resolve_token(
            std::env::var(Self::TOKEN_ENV).ok().as_deref(),
            std::env::var(Self::KEYS_ENV).ok().as_deref(),
        );
        Some(match token {
            Some(token) => Self::new(base_url).with_token(token),
            None => Self::new(base_url),
        })
    }

    /// Pick the token a client should present, from what the operator set.
    ///
    /// Pure, because the alternative is a test that mutates the process
    /// environment and races every other test in the binary.
    #[must_use]
    pub fn resolve_token(explicit: Option<&str>, service_keys: Option<&str>) -> Option<String> {
        if let Some(token) = explicit.map(str::trim).filter(|token| !token.is_empty()) {
            return Some(token.to_string());
        }
        service_keys?
            .split(',')
            .map(str::trim)
            .find(|token| !token.is_empty())
            .map(str::to_string)
    }

    /// The token this client presents, when it has one.
    #[must_use]
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Attach the bearer credential to a request, when there is one.
    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    /// The service's base URL.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn shares_url(&self) -> String {
        format!("{}/teleport/shares", self.base_url)
    }

    /// Upload a snapshot and return the token the service assigned.
    pub async fn share(&self, snapshot: &TeleportSnapshot) -> Result<String, TeleportError> {
        let body = serde_json::json!({ "snapshot": snapshot });
        let response = self
            .authorized(self.client.post(self.shares_url()).json(&body))
            .send()
            .await
            .map_err(|error| TeleportError::Service(error.to_string()))?;
        let status = response.status();
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|error| TeleportError::Service(error.to_string()))?;
        if !status.is_success() {
            return Err(TeleportError::Service(format!(
                "sharing failed ({status}): {}",
                value
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("no reason given")
            )));
        }
        value
            .get("token")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| TeleportError::Service("the service returned no token".to_string()))
    }

    /// Fetch the snapshot behind `token`.
    pub async fn join(&self, token: &str) -> Result<TeleportSnapshot, TeleportError> {
        let response = self
            .authorized(self.client.get(format!("{}/{token}", self.shares_url())))
            .send()
            .await
            .map_err(|error| TeleportError::Service(error.to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(TeleportError::SessionNotFound(token.to_string()));
        }
        if !response.status().is_success() {
            // The body's `error` field is the service's own words — for a refused
            // credential it says what to send, and a bare status code hid it.
            return Err(TeleportError::Service(format!(
                "joining failed: {}",
                failure_reason(response).await
            )));
        }
        response
            .json::<TeleportSnapshot>()
            .await
            .map_err(|error| TeleportError::Deserialize(error.to_string()))
    }

    /// The shares the service is holding.
    pub async fn list(&self) -> Result<Vec<ShareSummary>, TeleportError> {
        #[derive(serde::Deserialize)]
        struct Entry {
            token: String,
            #[serde(default)]
            session_id: Option<String>,
            #[serde(default)]
            created_at: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Listing {
            #[serde(default)]
            shares: Vec<Entry>,
        }
        let response = self
            .authorized(self.client.get(self.shares_url()))
            .send()
            .await
            .map_err(|error| TeleportError::Service(error.to_string()))?;
        if !response.status().is_success() {
            return Err(TeleportError::Service(format!(
                "listing failed: {}",
                failure_reason(response).await
            )));
        }
        let listing: Listing = response
            .json()
            .await
            .map_err(|error| TeleportError::Deserialize(error.to_string()))?;
        Ok(listing
            .shares
            .into_iter()
            .map(|entry| ShareSummary {
                token: entry.token,
                session_id: entry.session_id,
                created_at: entry.created_at,
            })
            .collect())
    }

    /// Revoke a share. `false` means the service did not have it.
    pub async fn revoke(&self, token: &str) -> Result<bool, TeleportError> {
        let response = self
            .authorized(self.client.delete(format!("{}/{token}", self.shares_url())))
            .send()
            .await
            .map_err(|error| TeleportError::Service(error.to_string()))?;
        match response.status() {
            status if status.is_success() => Ok(true),
            reqwest::StatusCode::NOT_FOUND => Ok(false),
            status => Err(TeleportError::Service(format!(
                "revoking failed ({status}): {}",
                failure_reason(response).await
            ))),
        }
    }
}

/// Manager for session teleportation and sharing.
#[derive(Debug, Clone)]
pub struct TeleportManager {
    /// Base directory for shared session storage.
    share_base: PathBuf,
    /// The service to use instead of the local directory, when configured.
    rendezvous: Option<TeleportRendezvous>,
}

impl TeleportManager {
    /// Create a new manager with the default share base (`~/.codape/teleport/shared`).
    #[must_use]
    pub fn new() -> Self {
        let share_base = home::home_dir()
            .unwrap_or_default()
            .join(".codape")
            .join("teleport")
            .join("shared");
        Self {
            share_base,
            rendezvous: None,
        }
    }

    /// Create a manager with a custom share base.
    #[must_use]
    pub const fn with_share_base(share_base: PathBuf) -> Self {
        Self {
            share_base,
            rendezvous: None,
        }
    }

    /// Use a rendezvous service for share/join/list/revoke.
    #[must_use]
    pub fn with_rendezvous(mut self, rendezvous: TeleportRendezvous) -> Self {
        self.rendezvous = Some(rendezvous);
        self
    }

    /// A manager configured from the environment: a rendezvous service when
    /// [`TeleportRendezvous::ENV`] is set, the local directory otherwise.
    #[must_use]
    pub fn from_env() -> Self {
        match TeleportRendezvous::from_env() {
            Some(rendezvous) => Self::new().with_rendezvous(rendezvous),
            None => Self::new(),
        }
    }

    /// The rendezvous service in use, when there is one.
    #[must_use]
    pub const fn rendezvous(&self) -> Option<&TeleportRendezvous> {
        self.rendezvous.as_ref()
    }

    /// Share a session: through the rendezvous service when one is configured,
    /// into the local directory otherwise.
    pub async fn share(&self, state: &SessionState) -> Result<String, TeleportError> {
        match &self.rendezvous {
            Some(rendezvous) => {
                rendezvous
                    .share(&TeleportSnapshot::from_session(state))
                    .await
            }
            None => self.share_session(state),
        }
    }

    /// Join a shared session: through the rendezvous service when one is
    /// configured, from the local directory otherwise.
    pub async fn join(&self, token: &str) -> Result<SessionState, TeleportError> {
        match &self.rendezvous {
            Some(rendezvous) => Ok(rendezvous.join(token).await?.to_session_state()),
            None => self.join_session(token),
        }
    }

    /// The live shares, from the service or the local directory.
    pub async fn list(&self) -> Result<Vec<ShareSummary>, TeleportError> {
        match &self.rendezvous {
            Some(rendezvous) => rendezvous.list().await,
            None => Ok(self
                .list_shares()
                .into_iter()
                .map(|token| ShareSummary {
                    token,
                    session_id: None,
                    created_at: None,
                })
                .collect()),
        }
    }

    /// Revoke a share, from the service or the local directory.
    pub async fn revoke(&self, token: &str) -> Result<bool, TeleportError> {
        match &self.rendezvous {
            Some(rendezvous) => rendezvous.revoke(token).await,
            None => self.revoke_share(token),
        }
    }

    /// Path to the teleport state file inside a directory.
    #[must_use]
    pub fn state_file_for(dir: &Path) -> PathBuf {
        dir.join(".codape").join("teleport_state.json")
    }

    /// Save a session snapshot to the given directory's `.codape/teleport_state.json`.
    pub fn save_to_directory(
        &self,
        state: &SessionState,
        dir: &Path,
    ) -> Result<PathBuf, TeleportError> {
        let codape_dir = dir.join(".codape");
        std::fs::create_dir_all(&codape_dir)?;
        let path = codape_dir.join("teleport_state.json");
        let snapshot = TeleportSnapshot::from_session(state);
        let json = serde_json::to_string_pretty(&snapshot)
            .map_err(|e| TeleportError::Serialize(e.to_string()))?;
        std::fs::write(&path, json)?;
        Ok(path)
    }

    /// Load a session snapshot from a directory's `.codape/teleport_state.json`.
    ///
    /// Returns `None` if the file does not exist.
    pub fn load_from_directory(&self, dir: &Path) -> Result<Option<SessionState>, TeleportError> {
        let path = Self::state_file_for(dir);
        if !path.exists() {
            return Ok(None);
        }
        let content = std::fs::read_to_string(&path)?;
        let snapshot: TeleportSnapshot = serde_json::from_str(&content)
            .map_err(|e| TeleportError::Deserialize(e.to_string()))?;
        Ok(Some(snapshot.to_session_state()))
    }

    /// Generate a share token and save the session snapshot.
    ///
    /// Returns the token string (8-character alphanumeric).
    pub fn share_session(&self, state: &SessionState) -> Result<String, TeleportError> {
        let token = Self::generate_token();
        std::fs::create_dir_all(&self.share_base)?;
        let path = self.share_base.join(format!("{token}.json"));
        let snapshot = TeleportSnapshot::from_session(state);
        let json = serde_json::to_string_pretty(&snapshot)
            .map_err(|e| TeleportError::Serialize(e.to_string()))?;
        std::fs::write(&path, json)?;
        Ok(token)
    }

    /// Join a shared session by token.
    ///
    /// Returns the deserialized `SessionState`.
    pub fn join_session(&self, token: &str) -> Result<SessionState, TeleportError> {
        if token.len() != 8 || !token.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(TeleportError::InvalidToken(token.into()));
        }
        let path = self.share_base.join(format!("{token}.json"));
        if !path.exists() {
            return Err(TeleportError::SessionNotFound(token.into()));
        }
        let content = std::fs::read_to_string(&path)?;
        let snapshot: TeleportSnapshot = serde_json::from_str(&content)
            .map_err(|e| TeleportError::Deserialize(e.to_string()))?;
        Ok(snapshot.to_session_state())
    }

    /// List active share tokens.
    #[must_use]
    pub fn list_shares(&self) -> Vec<String> {
        if !self.share_base.exists() {
            return Vec::new();
        }
        std::fs::read_dir(&self.share_base)
            .ok()
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| {
                        let path = e.path();
                        if path.extension().is_some_and(|ext| ext == "json") {
                            path.file_stem().map(|s| s.to_string_lossy().to_string())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Revoke a share token, deleting its stored snapshot.
    pub fn revoke_share(&self, token: &str) -> Result<bool, TeleportError> {
        let path = self.share_base.join(format!("{token}.json"));
        if path.exists() {
            std::fs::remove_file(&path)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Compute the delta between two session states.
    #[must_use]
    pub fn compute_delta(old: &SessionState, new: &SessionState) -> StateDelta {
        let old_snapshot = TeleportSnapshot::from_session(old);
        let new_snapshot = TeleportSnapshot::from_session(new);
        new_snapshot.delta_from(&old_snapshot)
    }

    fn generate_token() -> String {
        use rand::RngExt;
        const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let mut rng = rand::rng();
        (0..8)
            .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
            .collect()
    }
}

impl Default for TeleportManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codape_core::types::Message;
    use std::path::PathBuf;

    /// The client reads a token from the operator's variable, so the name must
    /// track the server's constant rather than resemble it.
    #[test]
    fn the_key_variable_matches_the_server_constant() {
        assert_eq!(
            TeleportRendezvous::KEYS_ENV,
            codape_server::SERVICE_TOKENS_ENV,
            "the client and the service read different variables"
        );
    }

    /// Explicit token wins; otherwise the first non-empty entry of the list.
    /// Whitespace-only and empty values resolve to *no* token rather than an empty
    /// bearer credential, which a service would reject with a confusing 401.
    #[test]
    fn a_client_token_prefers_the_explicit_variable() {
        assert_eq!(
            TeleportRendezvous::resolve_token(Some("  solo  "), Some("a,b")).as_deref(),
            Some("solo")
        );
        assert_eq!(
            TeleportRendezvous::resolve_token(None, Some(" , a,b")).as_deref(),
            Some("a"),
            "empty entries are skipped, exactly as the server parses the list"
        );
        assert_eq!(
            TeleportRendezvous::resolve_token(Some(""), Some("a,b")).as_deref(),
            Some("a")
        );
        assert_eq!(TeleportRendezvous::resolve_token(None, None), None);
        assert_eq!(
            TeleportRendezvous::resolve_token(Some("  "), Some(" , ")),
            None
        );
    }

    /// An empty token never reaches the wire: `Authorization: Bearer` with no
    /// value is a different bug to debug than no header at all.
    #[test]
    fn an_empty_token_is_not_treated_as_a_credential() {
        let rendezvous = TeleportRendezvous::new("http://127.0.0.1:9").with_token("   ");
        assert_eq!(rendezvous.token(), None);
        assert_eq!(
            TeleportRendezvous::new("http://127.0.0.1:9")
                .with_token("k")
                .token(),
            Some("k")
        );
    }
    #[test]
    fn snapshot_roundtrip() {
        let mut state = SessionState::new(PathBuf::from("/tmp/test"));
        state.messages.push(Message::user("hello"));
        state.messages.push(Message::assistant("world"));
        state.title = Some("Test Session".into());
        state.cost_usd = Some(0.01);

        let snapshot = TeleportSnapshot::from_session(&state);
        let restored = snapshot.to_session_state();

        assert_eq!(restored.session_id, state.session_id);
        assert_eq!(restored.title, state.title);
        assert_eq!(restored.messages.len(), state.messages.len());
        assert_eq!(restored.cost_usd, state.cost_usd);
        assert_eq!(restored.cwd, state.cwd);
    }

    #[test]
    fn save_and_load_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = TeleportManager::new();

        let mut state = SessionState::new(PathBuf::from("/tmp/test"));
        state.messages.push(Message::user("hello"));

        let path = mgr.save_to_directory(&state, tmp.path()).unwrap();
        assert!(path.exists());

        let loaded = mgr.load_from_directory(tmp.path()).unwrap();
        assert!(loaded.is_some());
        let loaded = loaded.unwrap();
        assert_eq!(loaded.messages.len(), 1);
    }

    #[test]
    fn load_missing_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = TeleportManager::new();
        let loaded = mgr.load_from_directory(tmp.path()).unwrap();
        assert!(loaded.is_none());
    }

    #[test]
    fn share_and_join() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = TeleportManager::with_share_base(tmp.path().to_path_buf());

        let mut state = SessionState::new(PathBuf::from("/tmp/test"));
        state.messages.push(Message::user("shared msg"));

        let token = mgr.share_session(&state).unwrap();
        assert_eq!(token.len(), 8);

        let joined = mgr.join_session(&token).unwrap();
        assert_eq!(joined.messages.len(), 1);
    }

    #[test]
    fn join_invalid_token() {
        let mgr = TeleportManager::new();
        let result = mgr.join_session("bad!");
        assert!(matches!(result, Err(TeleportError::InvalidToken(_))));
    }

    #[test]
    fn join_missing_token() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = TeleportManager::with_share_base(tmp.path().to_path_buf());
        let result = mgr.join_session("abc12345");
        assert!(matches!(result, Err(TeleportError::SessionNotFound(_))));
    }

    #[test]
    fn list_shares() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = TeleportManager::with_share_base(tmp.path().to_path_buf());

        let state = SessionState::new(PathBuf::from("/tmp/test"));
        let token = mgr.share_session(&state).unwrap();

        let shares = mgr.list_shares();
        assert!(shares.contains(&token));
    }

    #[test]
    fn revoke_share() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = TeleportManager::with_share_base(tmp.path().to_path_buf());

        let state = SessionState::new(PathBuf::from("/tmp/test"));
        let token = mgr.share_session(&state).unwrap();

        assert!(mgr.revoke_share(&token).unwrap());
        assert!(!mgr.revoke_share(&token).unwrap());
    }

    #[test]
    fn compute_session_delta() {
        let mut old = SessionState::new(PathBuf::from("/tmp/test"));
        old.messages.push(Message::user("old"));

        let mut new = SessionState::new(PathBuf::from("/tmp/test"));
        new.messages.push(Message::user("old"));
        new.messages.push(Message::assistant("new reply"));

        let delta = TeleportManager::compute_delta(&old, &new);
        assert!(!delta.is_empty());
    }
}
