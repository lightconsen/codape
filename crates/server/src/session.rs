//! Detached WebSocket session management with authentication, rate limiting,
//! and idle cleanup.

use codape_commands::registry::{CommandRegistry, register_all_commands};
use codape_core::engine::{QueryEngine, SubmitOptions};
use codape_core::types::EngineEvent;
use codape_session::engine_factory::{EngineFactory, EngineRequest, SessionEngineParts};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::auth::{AuthError, ServiceAuth};
use crate::filter::{CommandFilter, SafetyLevel};

mod protocol;
pub use protocol::{
    AttachFailure, AuthFailure, DAEMON_PROTOCOL_VERSION, PermissionDecision, ResumableSession,
    SessionInfo, WsAck, WsAuth, WsAuthRejected, WsEvent, WsRequest, WsRequestKind, WsResponse,
    WsResponseKind,
};
use protocol::{
    SUPPORTED_DAEMON_VERSIONS, confirmation_response, elicitation_frame, elicitation_result,
    mod_frames, next_elicitation, next_prompt, permission_frame, query_frame, resolve_surface,
};

// ─── Structured JSON Protocol Types ──────────────────────────────────────

/// How long a connection may say nothing before it is considered gone.
///
/// Matches the editor bridge's own frame timeout (600 s); a server that
/// cuts earlier contradicts it, and an idle cut mid-turn was exactly the
/// flat-300 s behavior. Applies only when nothing is owed to the client
/// (no running query, no unanswered permission).
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// Token-bucket rate limiter per session.
#[derive(Debug)]
struct TokenBucket {
    /// Maximum tokens.
    capacity: u32,
    /// Current tokens available.
    tokens: f64,
    /// Tokens added per second.
    refill_rate: f64,
    /// Last time tokens were refilled.
    last_refill: Instant,
}

impl TokenBucket {
    fn new(capacity: u32, refill_rate: f64) -> Self {
        Self {
            capacity,
            tokens: f64::from(capacity),
            refill_rate,
            last_refill: Instant::now(),
        }
    }

    /// Refill tokens based on elapsed time.
    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = elapsed
            .mul_add(self.refill_rate, self.tokens)
            .min(f64::from(self.capacity));
        self.last_refill = now;
    }

    /// Try to consume one token. Returns false if rate limit exceeded.
    fn try_consume(&mut self) -> bool {
        self.refill();
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// What kind of client opened a session.
///
/// The role decides which commands the session may resolve: a remote client
/// gets the read-only surface, a bridge session gets the limited-write one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    /// A client reaching the daemon over the network.
    #[default]
    Remote,
    /// A bridge session, which may also write inside its working directory.
    Bridge,
}

impl SessionRole {
    /// The command-safety level this role resolves commands at.
    #[must_use]
    pub const fn safety_level(self) -> SafetyLevel {
        match self {
            Self::Remote => SafetyLevel::Remote,
            Self::Bridge => SafetyLevel::Bridge,
        }
    }

    /// The role's name, for messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::Bridge => "bridge",
        }
    }
}

/// A connected WebSocket session.
#[derive(Debug, Clone)]
pub struct Session {
    /// The unique session identifier.
    pub id: String,
    /// The API key or token used for authentication.
    pub auth_token: String,
    /// What kind of client opened the session.
    pub role: SessionRole,
    /// When the session was created.
    pub created_at: Instant,
    /// Last activity timestamp.
    pub last_activity: Instant,
    /// Whether the session is authenticated.
    pub authenticated: bool,
    /// Whether a client connection currently holds this session.
    ///
    /// A session survives its connection: the conversation and the engine
    /// stay until the idle sweep, and the next auth may reattach to this id.
    /// While detached no one can watch frames, so a running query is
    /// interrupted at disconnect; starting one requires being attached.
    pub attached: bool,
}

/// Configuration for the daemon server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Valid API keys for authentication.
    pub valid_keys: Vec<String>,
    /// Serve without any API keys.
    ///
    /// Off by default: with no keys configured, an open server accepts any
    /// token from anyone who can reach the port. Turning this on is an
    /// explicit decision to run unauthenticated, and is meant for a loopback
    /// development session rather than anything reachable from a network.
    pub allow_anonymous: bool,
    /// Duration after which idle sessions are cleaned up.
    pub idle_timeout: Duration,
    /// Maximum number of concurrent sessions.
    pub max_sessions: usize,
    /// Maximum messages per minute per session (rate limit).
    pub rate_limit_per_minute: u32,
    /// Optional port for the HTTP health endpoint (None = disabled).
    pub health_port: Option<u16>,
    /// Optional path to SQLite database for session persistence.
    pub persist_path: Option<std::path::PathBuf>,
    /// The workspace whose transcripts the daemon may list and resume.
    ///
    /// Transcripts live under `<cwd>/.codape/transcripts`, so this is what
    /// `list_sessions` reports as resumable and what `resume_session` reads.
    /// `None` means the daemon serves queries only: there is no transcript
    /// store to offer, and `resume_session` says so rather than guessing a
    /// directory the client did not ask it to read.
    pub workspace: Option<std::path::PathBuf>,
    /// The permission mode served sessions run under, spelled the way
    /// `--permissions` takes it, and reported to each client in `session_ready`.
    ///
    /// The mode decides whether a `permission_request` can arrive at all: under
    /// `plan` or `dont-ask` a tool the mode refuses is denied without asking, so a
    /// host that built an approval UI needs to know this before it waits. `None`
    /// means whoever started the daemon did not say, and the event omits the field
    /// rather than inventing a value.
    pub permission_mode: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            valid_keys: Vec::new(),
            allow_anonymous: false,
            idle_timeout: Duration::from_secs(3600),
            max_sessions: 100,
            rate_limit_per_minute: 100,
            health_port: None,
            persist_path: None,
            workspace: None,
            permission_mode: None,
        }
    }
}

/// One session's engine and its event receiver.
///
/// Kept for the life of the session so a second query sees the first
/// exchange; a fresh engine per query would silently drop the conversation.
struct SessionEngine {
    engine: QueryEngine,
    events: tokio::sync::mpsc::UnboundedReceiver<EngineEvent>,
}

/// A session's engine, shared with the task running its query.
#[derive(Clone)]
struct SessionEngineSlot {
    engine: Arc<tokio::sync::Mutex<SessionEngine>>,
    interrupt: codape_core::engine::InterruptHandle,
    /// The bus the engine's permission prompts arrive on, cloned out so a
    /// `permission_response` can be delivered without taking the engine lock.
    ///
    /// Taking that lock from the connection loop would deadlock every
    /// answer: the query task holds it for the whole turn, and the turn is
    /// exactly what is waiting for the answer.
    confirmations: Option<codape_core::confirmation_bus::ConfirmationBus>,
    /// The bus the engine's elicitation questions arrive on, cloned out for
    /// the same deadlock-free reason as `confirmations`.
    elicitation: Option<codape_core::elicitation_bus::ElicitationBus>,
    /// The mod runtime's button handle, when this session loaded mods.
    ///
    /// Held here rather than reached through the engine so a press is answered
    /// without the engine lock: the handler runs on the mod worker, and the
    /// query task is what holds that lock while it waits for a tool.
    mod_ui: Option<codape_mods::ModUiHandle>,
}

impl std::fmt::Debug for SessionEngineSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SessionEngineSlot")
    }
}

/// The state every connection shares.
///
/// Behind a synchronous lock on purpose: it is only ever held for the short
/// bookkeeping a message needs, never across an `await`, and a guard that is
/// not `Send` makes the compiler enforce that in the tasks that serve
/// connections.
#[derive(Default)]
struct Shared {
    /// Active sessions.
    sessions: HashMap<String, Session>,
    /// Engines kept alive for the life of a session, keyed by session id.
    engines: HashMap<String, SessionEngineSlot>,
    /// Optional SQLite session store for persistence.
    store: Option<crate::persistence::SessionStore>,
    /// Monotonic source of session ids.
    next_session_id: u64,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Shared")
            .field("sessions", &self.sessions.len())
            .field("engines", &self.engines.len())
            .field("has_store", &self.store.is_some())
            .field("next_session_id", &self.next_session_id)
            .finish()
    }
}

/// The numeric part of a `sess_N` id, if it has one.
///
/// Restored rows are the only ids the process did not generate itself; a row
/// with a spelling this build does not recognise is skipped rather than
/// guessed at.
fn session_id_number(id: &str) -> Option<u64> {
    id.strip_prefix("sess_")?.parse().ok()
}

impl Shared {
    /// Open a session for a token that is allowed to have one.
    fn authenticate(
        &mut self,
        token: &str,
        role: SessionRole,
        config: &ServerConfig,
    ) -> Result<String, AuthFailure> {
        if config.valid_keys.is_empty() {
            if !config.allow_anonymous {
                return Err(AuthFailure::Unconfigured);
            }
        } else if let Err(error) =
            ServiceAuth::new(config.valid_keys.iter().cloned()).check_token(token)
        {
            // Same semantics as the exposure check (`ServiceAuth` trims and
            // drops empty tokens), so a trailing comma in `CODAPE_API_KEYS`
            // cannot mint an all-accepting empty key, and the comparison is
            // constant-time rather than an early-exiting `==`.
            return Err(match error {
                AuthError::Missing => AuthFailure::EmptyApiKey,
                AuthError::Invalid => AuthFailure::InvalidApiKey,
            });
        }
        if self.sessions.len() >= config.max_sessions {
            return Err(AuthFailure::MaxSessions);
        }

        // A counter, not `sessions.len()`: removing a session lowers the
        // length, so the next id would repeat one still in the map and
        // overwrite it.
        self.next_session_id += 1;
        let id = format!("sess_{}", self.next_session_id);
        let now = Instant::now();
        let session = Session {
            id: id.clone(),
            auth_token: token.to_string(),
            role,
            created_at: now,
            last_activity: now,
            authenticated: true,
            attached: true,
        };
        self.sessions.insert(id.clone(), session);

        // Persist to SQLite if configured. What reaches the file is a
        // fingerprint of the key, not the key: the row only has to say which
        // key opened the session.
        if let Some(ref mut store) = self.store {
            let session = self.sessions.get(&id).expect("just inserted");
            let fingerprint = store.fingerprint(&session.auth_token);
            let ps = crate::persistence::persist_session(session, fingerprint);
            if let Err(e) = store.save(&ps) {
                warn!("Failed to persist session {id}: {e}");
            }
        }

        Ok(id)
    }
}

impl Shared {
    /// Reattach a new connection to a live detached session.
    ///
    /// `Err(Busy)` when another client holds it — v1 serves one connection per
    /// session — and `Err(Unknown)` when the id is gone *or the token is not the one
    /// that opened it*, so the caller falls back to a fresh session rather than
    /// wedging on a cached id. A session id is not a credential: two clients holding
    /// different valid keys must not read each other's conversation, and one answer
    /// for both cases keeps the check from doubling as an id probe. The role is
    /// whatever the session was created with; a reconnect cannot widen it.
    fn attach(&mut self, id: &str, token: &str) -> Result<(), AttachFailure> {
        let Some(session) = self.sessions.get_mut(id) else {
            return Err(AttachFailure::Unknown);
        };
        if session.auth_token != token {
            return Err(AttachFailure::Unknown);
        }
        if session.attached {
            return Err(AttachFailure::Busy);
        }
        session.attached = true;
        session.last_activity = Instant::now();
        Ok(())
    }

    /// Release a session from its connection, keeping the conversation alive
    /// for a reattach until the idle sweep.
    fn detach(&mut self, session_id: &str) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.attached = false;
            session.last_activity = Instant::now();
        }
    }

    /// The token and role a session was opened with, for a `resume_session`
    /// that must mint under the same credentials.
    fn session_credentials(&self, session_id: &str) -> Option<(String, SessionRole)> {
        self.sessions
            .get(session_id)
            .map(|s| (s.auth_token.clone(), s.role))
    }

    /// Note that a session was used, so idle cleanup leaves it alone.
    fn record_activity(&mut self, session_id: &str) -> bool {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.last_activity = Instant::now();
            true
        } else {
            false
        }
    }

    /// Drop the sessions that have been idle past the timeout.
    ///
    /// This is also what ends a session now that a disconnect only detaches:
    /// the store row goes with it, or a daemon whose clients come and go would
    /// accumulate rows for conversations no one can return to.
    fn cleanup_idle(&mut self, timeout: Duration) -> Vec<String> {
        let now = Instant::now();
        let mut removed = Vec::new();

        self.sessions.retain(|id, session| {
            if now.duration_since(session.last_activity) > timeout {
                removed.push(id.clone());
                false
            } else {
                true
            }
        });
        for id in &removed {
            self.engines.remove(id);
            if let Some(ref mut store) = self.store
                && let Err(e) = store.remove(id)
            {
                warn!("Failed to remove session {id} from store: {e}");
            }
        }
        removed
    }

    /// End a session, in memory and in the store.
    fn disconnect(&mut self, session_id: &str) -> bool {
        self.engines.remove(session_id);
        let removed = self.sessions.remove(session_id).is_some();
        if removed
            && let Some(ref mut store) = self.store
            && let Err(e) = store.remove(session_id)
        {
            warn!("Failed to remove session {session_id} from store: {e}");
        }
        removed
    }
}

/// One WebSocket connection, with what it shares and what it owns.
struct Connection {
    config: ServerConfig,
    shared: Arc<parking_lot::Mutex<Shared>>,
    session_count_atomic: Arc<AtomicUsize>,
    engine_factory: Option<EngineFactory>,
    /// Every slash command this build knows about, for resolving what a
    /// remote or bridge session may run.
    commands: Arc<CommandRegistry>,
}

impl Connection {
    /// Authenticate the auth frame: reattach a named detached session,
    /// otherwise mint a fresh one. An unknown `session_id` is not an error —
    /// a client's stale id starts a new session rather than wedging the
    /// reconnect; a *busy* id is, because stealing a live client's session
    /// is worse than a second empty one.
    fn authenticate_or_attach(&self, auth: &WsAuth) -> Result<(String, bool), AuthFailure> {
        if let Some(requested) = auth.session_id.as_deref() {
            // The lock is scoped to the attempt: falling through authenticates,
            // which takes it again.
            let attempt = self.shared.lock().attach(requested, &auth.token);
            match attempt {
                Ok(()) => return Ok((requested.to_string(), true)),
                // Busy is the one answer the caller cannot work around: the session
                // exists and someone else holds it.
                Err(AttachFailure::Busy) => return Err(AuthFailure::SessionBusy),
                // Unknown (gone, or not this token's) means start fresh, not fail.
                Err(AttachFailure::Unknown) => {}
            }
        }
        let role = auth
            .role
            .as_deref()
            .and_then(|r| serde_json::from_value::<SessionRole>(serde_json::json!(r)).ok())
            .unwrap_or_default();
        self.authenticate(&auth.token, role).map(|id| (id, false))
    }

    /// Transcripts in the daemon's workspace that `resume_session` accepts.
    fn list_resumable(&self) -> Vec<ResumableSession> {
        let Some(workspace) = self.config.workspace.as_ref() else {
            return Vec::new();
        };
        let cwd = workspace.to_string_lossy();
        codape_session::session_resume::list_recent_sessions(&cwd, 50)
            .into_iter()
            .map(|meta| ResumableSession {
                id: meta.session_id,
                title: meta.ai_title.or(meta.tag),
                age_secs: chrono::Utc::now()
                    .signed_duration_since(meta.last_active_at)
                    .num_seconds(),
            })
            .collect()
    }

    fn authenticate(&self, token: &str, role: SessionRole) -> Result<String, AuthFailure> {
        let id = self.shared.lock().authenticate(token, role, &self.config)?;
        self.sync_session_count();
        Ok(id)
    }

    /// The role the session opened with, or the default when it is unknown.
    fn session_role(&self, session_id: &str) -> SessionRole {
        self.shared
            .lock()
            .sessions
            .get(session_id)
            .map_or_else(SessionRole::default, |session| session.role)
    }

    /// Resolve a command a remote or bridge session asked for.
    ///
    /// This is where the whitelists are enforced. A slash command has to be in
    /// the registry's availability matrix for the session's role; anything
    /// else is a shell command and has to pass the role's safety filter. A
    /// command that does not is never resolved, and the caller is told so.
    fn resolve_command(
        &self,
        role: SessionRole,
        line: &str,
    ) -> Result<(String, String), (String, String)> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Err(("empty_command".to_string(), "nothing to run".to_string()));
        }
        let level = role.safety_level();

        if let Some(rest) = trimmed.strip_prefix('/') {
            let name = rest.split_whitespace().next().unwrap_or("");
            let available = self.commands.available_commands(
                true,
                level == SafetyLevel::Remote,
                level == SafetyLevel::Bridge,
            );
            return available
                .iter()
                .find(|command| command.name == name)
                .map_or_else(
                    || {
                        Err((
                            "command_not_allowed".to_string(),
                            format!("/{name} is not available to a {} session", role.name()),
                        ))
                    },
                    |command| Ok((command.name.to_string(), command.description.to_string())),
                );
        }

        let allowed = match level {
            SafetyLevel::Remote => CommandFilter::is_remote_safe(trimmed),
            SafetyLevel::Bridge => CommandFilter::is_bridge_safe(trimmed),
        };
        if allowed {
            Ok((
                trimmed.to_string(),
                "allowed by the command whitelist".to_string(),
            ))
        } else {
            Err((
                "command_not_allowed".to_string(),
                format!(
                    "`{trimmed}` is not on the {} command whitelist",
                    role.name()
                ),
            ))
        }
    }

    fn record_activity(&self, session_id: &str) -> bool {
        self.shared.lock().record_activity(session_id)
    }

    fn session_count(&self) -> usize {
        self.shared.lock().sessions.len()
    }

    fn sync_session_count(&self) {
        self.session_count_atomic
            .store(self.shared.lock().sessions.len(), Ordering::Relaxed);
    }

    async fn serve(&self, stream: TcpStream) {
        let ws_result = tokio_tungstenite::accept_async(stream).await;
        let mut ws = match ws_result {
            Ok(ws) => ws,
            Err(e) => {
                warn!("WebSocket handshake failed: {e}");
                return;
            }
        };

        // First message must be auth token
        let auth_msg = match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => t,
            Ok(Some(Ok(other))) => {
                warn!("expected auth text, got: {other:?}");
                let _ = ws
                    .send(Message::Text(
                        r#"{"error":"auth required"}"#.to_string().into(),
                    ))
                    .await;
                return;
            }
            Ok(Some(Err(e))) => {
                warn!("WebSocket error during auth: {e}");
                return;
            }
            Ok(None) => {
                debug!("client disconnected before auth");
                return;
            }
            Err(_) => {
                warn!("auth timeout");
                let _ = ws
                    .send(Message::Text(
                        r#"{"error":"auth timeout"}"#.to_string().into(),
                    ))
                    .await;
                return;
            }
        };

        // Parse the auth frame: {"token", "role"?, "session_id"?, "version"?}.
        // A non-JSON first message is a raw token, as before; absent fields
        // keep the pre-versioning semantics.
        let auth: WsAuth = serde_json::from_str::<serde_json::Value>(&auth_msg).map_or_else(
            |_| WsAuth {
                token: auth_msg.to_string(),
                role: None,
                session_id: None,
                surface: None,
                version: None,
            },
            |v| WsAuth {
                token: v
                    .get("token")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
                role: v.get("role").and_then(|r| r.as_str()).map(str::to_string),
                session_id: v
                    .get("session_id")
                    .and_then(|s| s.as_str())
                    .map(str::to_string),
                surface: v
                    .get("surface")
                    .and_then(|s| s.as_str())
                    .map(str::to_string),
                version: v
                    .get("version")
                    .and_then(serde_json::Value::as_u64)
                    .map(|x| x as u32),
            },
        );
        // MCP-style negotiation: honor a version the server knows, fall back
        // to its own otherwise. The ack says which is in force.
        let protocol_version = auth
            .version
            .filter(|v| SUPPORTED_DAEMON_VERSIONS.contains(v))
            .unwrap_or(DAEMON_PROTOCOL_VERSION);

        // Resolved once for the connection: whichever query first builds this
        // session's engine carries this surface into the mod runtime, and the
        // surface cannot change under a runtime that already answered on it.
        let surface = resolve_surface(auth.surface.as_deref());
        let (session_id, reattached) = match self.authenticate_or_attach(&auth) {
            Ok(v) => v,
            Err(e) => {
                warn!("authentication failed: {e}");
                let _ = ws
                    .send(Message::Text(
                        serde_json::to_string(&WsAuthRejected {
                            error: e.to_string(),
                            code: e.code().to_string(),
                        })
                        .expect("an error message is serializable")
                        .into(),
                    ))
                    .await;
                return;
            }
        };

        let _ = ws
            .send(Message::Text(
                serde_json::to_string(&WsAck {
                    session_id: session_id.clone(),
                    protocol_version,
                })
                .expect("an ack is serializable")
                .into(),
            ))
            .await;
        if reattached {
            info!("session {session_id} reattached");
        }

        info!(
            "session {session_id} authenticated, {} active",
            self.session_count()
        );

        // Per-connection rate limiter
        let refill_rate = f64::from(self.config.rate_limit_per_minute) / 60.0;
        let mut limiter = TokenBucket::new(self.config.rate_limit_per_minute, refill_rate);

        // Send session-ready event
        let ready = WsEvent::SessionReady {
            session_id: session_id.clone(),
            permission_mode: self.config.permission_mode.clone(),
        };
        let _ = ws
            .send(Message::Text(serde_json::to_string(&ready).unwrap().into()))
            .await;

        // Message loop with structured JSON protocol.
        //
        // Outgoing frames go through a channel so a query running in its own
        // task can stream while this loop keeps reading: the socket has one
        // writer, and it is here.
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        // The queries this connection has running, so Ctrl+C and a disconnect
        // can reach them. A session belongs to one connection, so this is
        // per-connection state rather than shared.
        let mut running_queries: HashMap<String, codape_core::engine::InterruptHandle> =
            HashMap::new();
        // How long a connection may say nothing before it is considered gone.
        // The editor's own bridge frame timeout is 600 s; a server that cuts
        // at 300 s contradicts it.

        loop {
            tokio::select! {
                // A frame from a query running in its own task.
                Some(frame) = out_rx.recv() => {
                    if let Err(e) = ws.send(Message::Text(frame.into())).await {
                        warn!("send error for session {session_id}: {e}");
                        break;
                    }
                }
                incoming = tokio::time::timeout(
                    // A connection with work in flight — a running query or a
                    // permission the client has not answered — is not idle:
                    // the flat 300 s read timeout cut long tool calls (a
                    // `cargo build`, an editor-side approval the person took
                    // more than five minutes on) off mid-flight and
                    // interrupted the query nobody asked to stop. The
                    // read-timeout only judges a connection that is waiting
                    // for the client's next word with nothing owed to it.
                    if running_queries.is_empty() {
                        READ_IDLE_TIMEOUT
                    } else {
                        Duration::from_secs(u64::MAX / 2)
                    },
                    ws.next(),
                ) => {
                    match incoming {
                        Ok(Some(Ok(Message::Text(text)))) => {
                            // Rate limit check
                            if !limiter.try_consume() {
                                let evt = WsEvent::RateLimited;
                                let _ = ws
                                    .send(Message::Text(
                                        serde_json::to_string(&evt).unwrap().into(),
                                    ))
                                    .await;
                                continue;
                            }
                            self.record_activity(&session_id);
                            debug!("session {session_id} received: {text}");

                            // A query answers through the channel as it runs;
                            // everything else answers here.
                            let Some(response) =
                                self.handle_message(
                                    &session_id,
                                    &text,
                                    &out_tx,
                                    &mut running_queries,
                                    &surface,
                                )
                            else {
                                continue;
                            };
                            let json = serde_json::to_string(&response).unwrap();
                            if let Err(e) = ws.send(Message::Text(json.into())).await {
                                warn!("send error for session {session_id}: {e}");
                                break;
                            }
                        }
                        Ok(Some(Ok(Message::Close(_)))) => {
                            debug!("session {session_id} closed connection");
                            break;
                        }
                        Ok(Some(Ok(Message::Ping(data)))) => {
                            if let Err(e) = ws.send(Message::Pong(data)).await {
                                warn!("pong error for session {session_id}: {e}");
                                break;
                            }
                        }
                        Ok(Some(Err(e))) => {
                            warn!("WebSocket error for session {session_id}: {e}");
                            break;
                        }
                        Ok(None) => {
                            debug!("session {session_id} stream ended");
                            break;
                        }
                        Err(_) => {
                            warn!("session {session_id} message timeout");
                            break;
                        }
                        _ => {
                            // Ignore Binary, Pong, Frame, and other message types
                        }
                    }
                }
            }
        }

        // A query still running when the connection goes away is stopped:
        // nothing is listening for its answer, and it would keep using the
        // account and the filesystem otherwise.
        if let Some(handle) = running_queries.remove(&session_id) {
            handle.interrupt();
        }
        // A prompt still waiting for an answer is abandoned, not denied: the
        // person did not say no, nobody is left to ask. Without this the
        // engine waits on the bus forever and the turn never ends.
        //
        // The bus is cloned out before the await: the guard is not `Send`, and
        // holding it across `abandon_all` would make the whole connection
        // future unspawnable.
        let (waiting_bus, waiting_elicitations) = {
            let shared = self.shared.lock();
            let slot = shared.engines.get(&session_id);
            (
                slot.and_then(|s| s.confirmations.clone()),
                slot.and_then(|s| s.elicitation.clone()),
            )
        };
        if let Some(bus) = waiting_bus {
            let abandoned = bus.abandon_all().await;
            if abandoned > 0 {
                debug!("session {session_id} disconnected with {abandoned} unanswered prompt(s)");
            }
        }
        if let Some(bus) = waiting_elicitations {
            let abandoned = bus.abandon_all().await;
            if abandoned > 0 {
                debug!("session {session_id} disconnected with {abandoned} unanswered question(s)");
            }
        }

        // The session survives its connection, detached, so a reconnect can
        // reattach to the same conversation; the idle sweep owns the rest.
        self.shared.lock().detach(&session_id);
        info!(
            "session {session_id} disconnected, {} active",
            self.session_count()
        );
    }

    /// Route a structured JSON message to the appropriate handler.
    ///
    /// A query does not return a response: it starts a task that streams the
    /// answer over `out`. Everything else answers immediately.
    fn handle_message(
        &self,
        session_id: &str,
        text: &str,
        out: &tokio::sync::mpsc::UnboundedSender<String>,
        running_queries: &mut HashMap<String, codape_core::engine::InterruptHandle>,
        surface: &codape_core::surface::SurfaceDescriptor,
    ) -> Option<WsResponse> {
        let req: WsRequest = match serde_json::from_str(text) {
            Ok(r) => r,
            Err(e) => {
                return Some(WsResponse::error(
                    "unknown",
                    "parse_error",
                    &format!("invalid JSON request: {e}"),
                ));
            }
        };

        match req.kind {
            WsRequestKind::ListSessions => {
                let sessions: Vec<SessionInfo> = {
                    let shared = self.shared.lock();
                    shared
                        .sessions
                        .values()
                        .map(|sess| SessionInfo {
                            id: sess.id.clone(),
                            attached: sess.attached,
                            role: match sess.role {
                                SessionRole::Remote => "remote",
                                SessionRole::Bridge => "bridge",
                            }
                            .to_string(),
                        })
                        .collect()
                };
                Some(WsResponse {
                    id: req.id,
                    kind: WsResponseKind::SessionList {
                        sessions,
                        resumable: self.list_resumable(),
                    },
                })
            }
            WsRequestKind::ResumeSession { transcript_id } => {
                if !codape_core::session_id::is_safe_path_segment(&transcript_id) {
                    return Some(WsResponse::error(
                        &req.id,
                        "invalid_session_id",
                        "the transcript id must be a safe path segment",
                    ));
                }
                let Some(workspace) = self.config.workspace.as_ref() else {
                    return Some(WsResponse::error(
                        &req.id,
                        "no_workspace",
                        "this daemon was started without a workspace, so nothing is resumable",
                    ));
                };
                let messages = match codape_session::session_resume::load_resume_messages(
                    &workspace.to_string_lossy(),
                    &transcript_id,
                ) {
                    Ok(messages) => messages,
                    Err(e) => {
                        return Some(WsResponse::error(
                            &req.id,
                            "not_resumable",
                            &format!("could not read transcript {transcript_id}: {e}"),
                        ));
                    }
                };
                let Some(factory) = self.engine_factory.clone() else {
                    return Some(WsResponse::error(
                        &req.id,
                        "no_engine",
                        "this server was started without a query engine",
                    ));
                };
                let Some((token, role)) = self.shared.lock().session_credentials(session_id) else {
                    return Some(WsResponse::error(
                        &req.id,
                        "no_session",
                        "the requesting session is gone",
                    ));
                };
                let minted = self.shared.lock().authenticate(&token, role, &self.config);
                let new_id = match minted {
                    Ok(id) => id,
                    Err(e) => {
                        return Some(WsResponse::error(&req.id, e.code(), &e.to_string()));
                    }
                };
                // Create and seed the engine slot now, so the resumed history
                // is in place before the first query even if no one ever
                // attaches to start one.
                let mut parts = factory(EngineRequest {
                    surface: surface.clone(),
                });
                let mut resumed = parts.engine.session().clone();
                resumed.messages = messages;
                parts.engine.set_session(resumed);
                let slot = SessionEngineSlot {
                    interrupt: parts.engine.interrupt_handle(),
                    engine: Arc::new(tokio::sync::Mutex::new(SessionEngine {
                        engine: parts.engine,
                        events: parts.events,
                    })),
                    confirmations: parts.confirmations,
                    elicitation: parts.elicitation,
                    mod_ui: parts.mod_ui,
                };
                // The fresh session is detached until the client attaches.
                self.shared.lock().detach(&new_id);
                self.shared.lock().engines.insert(new_id.clone(), slot);
                Some(WsResponse {
                    id: req.id,
                    kind: WsResponseKind::SessionResumed {
                        session_id: new_id,
                        transcript_id,
                    },
                })
            }
            WsRequestKind::Query { content } => {
                debug!(
                    "query from session {session_id}: {}",
                    content.chars().take(80).collect::<String>()
                );

                let Some(factory) = self.engine_factory.clone() else {
                    return Some(WsResponse::error(
                        &req.id,
                        "no_engine",
                        "this server was started without a query engine, so there is nothing to \
                         run the query on",
                    ));
                };

                // One engine per session: a fresh engine for every query
                // would drop the conversation between messages. The engine is
                // kept behind an async lock, which also serialises queries on
                // one session (a turn needs `&mut`).
                let slot = {
                    let mut shared = self.shared.lock();
                    if let Some(slot) = shared.engines.get(session_id) {
                        slot.clone()
                    } else {
                        let SessionEngineParts {
                            engine,
                            events,
                            confirmations,
                            elicitation,
                            mod_ui,
                        } = factory(EngineRequest {
                            surface: surface.clone(),
                        });
                        let slot = SessionEngineSlot {
                            interrupt: engine.interrupt_handle(),
                            engine: Arc::new(tokio::sync::Mutex::new(SessionEngine {
                                engine,
                                events,
                            })),
                            confirmations,
                            elicitation,
                            mod_ui,
                        };
                        shared.engines.insert(session_id.to_string(), slot.clone());
                        slot
                    }
                };
                running_queries.insert(session_id.to_string(), slot.interrupt.clone());

                let id = req.id.clone();
                let out = out.clone();
                // Prompts arrive on the bus, not on the event stream: the
                // engine asks through it and waits. They are pumped by the
                // same task that pumps the event stream — one writer, so a
                // prompt cannot overtake the `tool_call_start` it belongs to.
                let confirmations = slot.confirmations.clone();
                let elicitation = slot.elicitation.clone();
                tokio::spawn(async move {
                    let mut guard = slot.engine.lock().await;
                    let SessionEngine { engine, events } = &mut *guard;

                    // Pump the answer while the turn runs, in this task, so
                    // the receiver stays with the engine for the next query.
                    //
                    // Every event the engine emits goes out, not just text:
                    // a client that only sees `stream_chunk` can show an
                    // answer, but not the command that produced it.
                    let result = {
                        let submit = engine.submit_streaming(content, SubmitOptions::default());
                        tokio::pin!(submit);
                        // Re-armed after each prompt: a pinned future that has
                        // already resolved must not be polled again.
                        let mut prompts = Box::pin(next_prompt(confirmations.clone()));
                        let mut elicitations = Box::pin(next_elicitation(elicitation.clone()));
                        loop {
                            tokio::select! {
                                // Events first: a prompt that is emitted
                                // after a tool call must not overtake it.
                                biased;
                                Some(event) = events.recv() => {
                                    if let Some(frame) = query_frame(&id, event)
                                        && out.send(frame).is_err() {
                                        // The client is gone; the connection
                                        // loop will interrupt the turn on
                                        // disconnect.
                                        break Err("client disconnected".to_string());
                                    }
                                }
                                request = &mut prompts => {
                                    if let Some(request) = request
                                        && let Some(frame) = permission_frame(&id, &request)
                                        && out.send(frame).is_err() {
                                        break Err("client disconnected".to_string());
                                    }
                                    prompts = Box::pin(next_prompt(confirmations.clone()));
                                }
                                request = &mut elicitations => {
                                    if let Some(request) = request
                                        && let Some(frame) = elicitation_frame(&id, &request)
                                        && out.send(frame).is_err() {
                                        break Err("client disconnected".to_string());
                                    }
                                    elicitations = Box::pin(next_elicitation(elicitation.clone()));
                                }
                                result = &mut submit => break result,
                            }
                        }
                    };

                    // Forward frames that were queued after the turn future
                    // completed, then release the engine for the next query.
                    while let Ok(event) = events.try_recv() {
                        if let Some(frame) = query_frame(&id, event) {
                            let _ = out.send(frame);
                        }
                    }
                    drop(guard);

                    let frame = match result {
                        Ok(reason) => WsResponse {
                            id,
                            kind: WsResponseKind::QueryDone {
                                reason: reason.to_string(),
                            },
                        },
                        Err(error) => WsResponse::error(&id, "query_failed", &error),
                    };
                    if let Ok(json) = serde_json::to_string(&frame) {
                        let _ = out.send(json);
                    }
                    // The handle stays until the session ends: `Interrupt`
                    // needs to find it while the query is in flight.
                });

                None
            }
            WsRequestKind::ModActivate { pressed } => {
                let handle = self
                    .shared
                    .lock()
                    .engines
                    .get(session_id)
                    .and_then(|slot| slot.mod_ui.clone());
                let Some(handle) = handle else {
                    return Some(WsResponse::error(
                        &req.id,
                        "no_mods",
                        "this session loaded no mods, so no button is waiting for a press",
                    ));
                };
                // The worker answers on a sync channel with a reply budget, so
                // this is blocking work: it runs off the connection task, which
                // also keeps the engine lock out of it (the turn that drew the
                // button may well be the one waiting on the answer).
                let out = out.clone();
                let query_id = req.id.clone();
                tokio::spawn(async move {
                    let ack = pressed.clone();
                    let frames = match tokio::task::spawn_blocking(move || {
                        handle.activate(&pressed)
                    })
                    .await
                    {
                        Ok(Ok(activation)) => {
                            // Acknowledge first: a client that correlates its own
                            // request id to this frame learns the press landed
                            // even when the handler drew nothing.
                            let mut frames = Vec::new();
                            if let Ok(json) = serde_json::to_string(&WsResponse {
                                id: query_id.clone(),
                                kind: WsResponseKind::ModRecorded { pressed: ack },
                            }) {
                                frames.push(json);
                            }
                            frames.extend(mod_frames(&query_id, &activation));
                            frames
                        }
                        // A press the runtime could not answer is reported, not
                        // swallowed: waiting for a repaint that will not come is
                        // the one thing a client cannot debug.
                        Ok(Err(error)) => vec![
                            serde_json::to_string(&WsResponse::error(
                                &query_id,
                                "mod_not_answered",
                                &format!("the mod did not answer the press: {error}"),
                            ))
                            .unwrap_or_default(),
                        ],
                        Err(error) => vec![
                            serde_json::to_string(&WsResponse::error(
                                &query_id,
                                "mod_not_answered",
                                &format!("the mod activation task was lost: {error}"),
                            ))
                            .unwrap_or_default(),
                        ],
                    };
                    for frame in frames {
                        if !frame.is_empty() {
                            let _ = out.send(frame);
                        }
                    }
                });
                None
            }
            WsRequestKind::Interrupt => {
                let interrupted = running_queries.get(session_id).is_some_and(|handle| {
                    handle.interrupt();
                    true
                });
                Some(WsResponse {
                    id: req.id,
                    kind: WsResponseKind::QueryDone {
                        reason: if interrupted {
                            "interrupted".to_string()
                        } else {
                            "nothing running".to_string()
                        },
                    },
                })
            }
            WsRequestKind::Ping => Some(WsResponse::pong(&req.id)),
            WsRequestKind::Command { line } => {
                let role = self.session_role(session_id);
                match self.resolve_command(role, &line) {
                    Ok((command, description)) => Some(WsResponse {
                        id: req.id,
                        kind: WsResponseKind::CommandResolved {
                            command,
                            description,
                        },
                    }),
                    Err((code, message)) => Some(WsResponse::error(&req.id, &code, &message)),
                }
            }
            WsRequestKind::PermissionResponse { decision } => {
                let bus = self
                    .shared
                    .lock()
                    .engines
                    .get(session_id)
                    .and_then(|slot| slot.confirmations.clone());
                let Some(bus) = bus else {
                    return Some(WsResponse::error(
                        &req.id,
                        "no_pending_request",
                        "this session has no confirmation channel, so nothing is waiting for an \
                         answer",
                    ));
                };
                // Delivered without taking the engine lock: the query task
                // holds it for the whole turn, and that turn is what is
                // waiting for this answer. The send happens on its own task
                // for the same reason at the next level up — the bus is
                // async, and this handler is not.
                let id = req.id.clone();
                let out = out.clone();
                tokio::spawn(async move {
                    let delivered = bus.respond(&id, confirmation_response(decision)).await;
                    let frame = if delivered {
                        WsResponse {
                            id,
                            kind: WsResponseKind::PermissionRecorded { decision },
                        }
                    } else {
                        WsResponse::error(
                            &id,
                            "no_pending_request",
                            "no permission prompt is waiting under that id",
                        )
                    };
                    if let Ok(json) = serde_json::to_string(&frame) {
                        let _ = out.send(json);
                    }
                });
                None
            }
            WsRequestKind::ElicitationResponse {
                selected,
                other_text,
                cancel,
            } => {
                let bus = self
                    .shared
                    .lock()
                    .engines
                    .get(session_id)
                    .and_then(|slot| slot.elicitation.clone());
                let Some(bus) = bus else {
                    return Some(WsResponse::error(
                        &req.id,
                        "no_pending_request",
                        "this session has no elicitation channel, so nothing is waiting for an \
                         answer",
                    ));
                };
                // Delivered without the engine lock, for the same reason as a
                // permission response: the turn holding the lock is what waits.
                let id = req.id.clone();
                let out = out.clone();
                let result = elicitation_result(&id, selected, other_text, cancel);
                tokio::spawn(async move {
                    let delivered = bus.respond(&id, result).await;
                    let frame = if delivered {
                        WsResponse {
                            id,
                            kind: WsResponseKind::Notification {
                                message: "elicitation recorded".to_string(),
                            },
                        }
                    } else {
                        WsResponse::error(
                            &id,
                            "no_pending_request",
                            "no elicitation is waiting under that id",
                        )
                    };
                    if let Ok(json) = serde_json::to_string(&frame) {
                        let _ = out.send(json);
                    }
                });
                None
            }
        }
    }
}
/// Server for managing detached sessions over WebSocket.
pub struct DaemonServer {
    /// Server configuration.
    config: ServerConfig,
    /// Session bookkeeping, shared with the task serving each connection.
    shared: Arc<parking_lot::Mutex<Shared>>,
    /// Thread-safe session count for the health endpoint.
    session_count_atomic: Arc<AtomicUsize>,
    /// How a session's queries reach a model, when one was supplied.
    engine_factory: Option<EngineFactory>,
    /// Called with the address the listener actually bound.
    ///
    /// The port a caller passes can be `0`, and a daemon that answers on a
    /// port nobody wrote down is unreachable. This is how the caller learns
    /// the one that was chosen, before the accept loop starts.
    listening_hook: Option<Arc<dyn Fn(SocketAddr) + Send + Sync>>,
}

impl std::fmt::Debug for DaemonServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonServer")
            .field("sessions", &self.shared.lock().sessions.len())
            .field("has_engine", &self.engine_factory.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for DaemonServer {
    fn default() -> Self {
        Self::new()
    }
}

impl DaemonServer {
    /// Supply the engine sessions run their queries on.
    ///
    /// Without one, a query is refused with `no_engine` rather than answered:
    /// a server that cannot run a query has nothing true to say about one.
    pub fn set_engine_factory(&mut self, factory: EngineFactory) {
        self.engine_factory = Some(factory);
    }

    /// Be told the address the listener bound, once it has.
    ///
    /// Called from inside [`run`](Self::run), after the bind and before the
    /// first connection is accepted, so a caller can record the port a client
    /// has to connect to. Nothing else can know it: the configured port may
    /// be `0`.
    pub fn on_listening(&mut self, hook: impl Fn(SocketAddr) + Send + Sync + 'static) {
        self.listening_hook = Some(Arc::new(hook));
    }

    /// Create a new daemon server with default config.
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: ServerConfig::default(),
            shared: Arc::new(parking_lot::Mutex::new(Shared::default())),
            session_count_atomic: Arc::new(AtomicUsize::new(0)),
            engine_factory: None,
            listening_hook: None,
        }
    }

    /// Create a new daemon server with the given config.
    #[must_use]
    pub fn with_config(config: ServerConfig) -> Self {
        // Take the path out first so the config itself can move into `server`
        // instead of being cloned.
        let persist_path = config.persist_path.clone();
        let server = Self {
            config,
            shared: Arc::new(parking_lot::Mutex::new(Shared::default())),
            session_count_atomic: Arc::new(AtomicUsize::new(0)),
            engine_factory: None,
            listening_hook: None,
        };

        // Initialize persistence if configured
        if let Some(ref path) = persist_path {
            match crate::persistence::SessionStore::open(path) {
                Ok(store) => {
                    // Restore previous sessions
                    let restored = store.load_all().unwrap_or_default();
                    let mut shared = server.shared.lock();
                    for ps in &restored {
                        let session = crate::persistence::restore_session(ps);
                        shared.sessions.insert(session.id.clone(), session);
                    }
                    // The counter starts at zero in a fresh process, but the
                    // ids it would hand out may already belong to restored
                    // sessions — the first new auth would overwrite `sess_1`.
                    // Resume past the highest id that came back.
                    shared.next_session_id = restored
                        .iter()
                        .filter_map(|ps| session_id_number(&ps.id))
                        .max()
                        .unwrap_or(0);
                    if !restored.is_empty() {
                        info!("Restored {} sessions from database", restored.len());
                    }
                    shared.store = Some(store);
                }
                Err(e) => {
                    warn!("Failed to open session store at {:?}: {}", path, e);
                }
            }
        }

        server.sync_session_count();
        server
    }

    /// Authenticate a new session with the given token.
    ///
    /// The session gets the default role; [`Self::authenticate_as`] names one.
    pub fn authenticate(&mut self, token: &str) -> Result<String, AuthFailure> {
        self.authenticate_as(token, SessionRole::default())
    }

    /// Authenticate a new session with the given token and role.
    pub fn authenticate_as(
        &mut self,
        token: &str,
        role: SessionRole,
    ) -> Result<String, AuthFailure> {
        let id = self.shared.lock().authenticate(token, role, &self.config)?;
        self.sync_session_count();
        Ok(id)
    }

    /// Record activity for a session (resets idle timer).
    pub fn record_activity(&mut self, session_id: &str) -> bool {
        self.shared.lock().record_activity(session_id)
    }

    /// Remove idle sessions that have exceeded the timeout.
    pub fn cleanup_idle(&mut self) -> Vec<String> {
        let removed = self.shared.lock().cleanup_idle(self.config.idle_timeout);
        self.sync_session_count();
        removed
    }

    /// List all active sessions.
    #[must_use]
    /// The active sessions, as copies.
    ///
    /// Copies rather than references: the bookkeeping is behind a lock now, and
    /// a reference out of it would outlive the guard.
    pub fn list_sessions(&self) -> Vec<Session> {
        self.shared.lock().sessions.values().cloned().collect()
    }

    /// Get a session by ID.
    #[must_use]
    pub fn get_session(&self, session_id: &str) -> Option<Session> {
        self.shared.lock().sessions.get(session_id).cloned()
    }

    /// Disconnect a session.
    pub fn disconnect(&mut self, session_id: &str) -> bool {
        let removed = self.shared.lock().disconnect(session_id);
        if removed {
            self.sync_session_count();
        }
        removed
    }

    /// Number of active sessions.
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.session_count_atomic.load(Ordering::Relaxed)
    }

    /// Update the atomic session counter (called after sessions change).
    fn sync_session_count(&self) {
        self.session_count_atomic
            .store(self.shared.lock().sessions.len(), Ordering::Relaxed);
    }

    /// Start the WebSocket server and accept connections.
    ///
    /// Binds a TCP listener on the given address, upgrades connections to
    /// WebSocket, authenticates clients, and routes messages.
    /// If `config.health_port` is set, spawns a lightweight HTTP server
    /// on that port serving a `/health` endpoint.
    pub async fn run(&mut self, addr: SocketAddr) -> Result<(), String> {
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| format!("failed to bind TCP listener: {e}"))?;

        // The configured address may name port `0`; the listener knows the
        // one it actually took, and that is what a client has to be told.
        let bound = listener
            .local_addr()
            .map_err(|e| format!("bound listener has no address: {e}"))?;
        info!("WebSocket server listening on ws://{bound}");
        if let Some(hook) = self.listening_hook.clone() {
            hook(bound);
        }

        // Spawn health endpoint if configured
        if let Some(health_port) = self.config.health_port {
            let counter = Arc::clone(&self.session_count_atomic);
            tokio::spawn(async move {
                run_health_server(health_port, counter).await;
            });
        }

        let mut cleanup_interval = tokio::time::interval(Duration::from_secs(60));

        // Built once: the registry is the availability matrix a session's
        // command resolution is checked against.
        let commands = Arc::new({
            let mut registry = CommandRegistry::new();
            register_all_commands(&mut registry);
            registry
        });

        loop {
            tokio::select! {
                accept_result = listener.accept() => {
                    match accept_result {
                        Ok((stream, peer)) => {
                            debug!("new TCP connection from {peer}");
                            // Served in its own task. Awaiting the connection
                            // here meant one client held the accept loop for as
                            // long as it stayed connected: no second client
                            // could connect, and the idle sweep above never
                            // ran.
                            let connection = Connection {
                                config: self.config.clone(),
                                shared: Arc::clone(&self.shared),
                                session_count_atomic: Arc::clone(&self.session_count_atomic),
                                engine_factory: self.engine_factory.clone(),
                                commands: Arc::clone(&commands),
                            };
                            tokio::spawn(async move {
                                connection.serve(stream).await;
                            });
                        }
                        Err(e) => {
                            warn!("accept error: {e}");
                            // A listener whose descriptor table is exhausted
                            // (or otherwise broken) fails accept() instantly;
                            // a plain `continue` would spin at 100% CPU. Back
                            // off the same way the transport retries do.
                            tokio::time::sleep(std::time::Duration::from_millis(
                                100,
                            ))
                            .await;
                        }
                    }
                }
                _ = cleanup_interval.tick() => {
                    let removed = self.cleanup_idle();
                    if !removed.is_empty() {
                        info!("cleaned up {} idle sessions: {:?}", removed.len(), removed);
                    }
                }
            }
        }
    }
}

/// Lightweight HTTP server serving a single `/health` endpoint.
async fn run_health_server(port: u16, session_count: Arc<AtomicUsize>) {
    // The health endpoint has no authentication and reports the session
    // count — binding it to every interface used to bypass the "non-loopback
    // requires a token" invariant the main listener enforces. Loopback only:
    // the operator who wants it reachable off-host can proxy it like any
    // other unauthenticated admin surface.
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            warn!("failed to bind health endpoint on port {port}: {e}");
            return;
        }
    };
    info!("Health endpoint listening on http://127.0.0.1:{port}/health");

    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // An accept error here is instant-repeat territory too; a
            // short sleep keeps a broken listener from spinning.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            continue;
        };
        let counter = Arc::clone(&session_count);
        tokio::spawn(async move {
            let _ = handle_health_request(stream, counter).await;
        });
    }
}

async fn handle_health_request(
    stream: TcpStream,
    session_count: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (mut reader, mut writer) = stream.into_split();

    // Read the HTTP request (just need the first line)
    let mut buf = [0u8; 1024];
    let n = reader.read(&mut buf).await?;
    let request = String::from_utf8_lossy(&buf[..n]);
    let first_line = request.lines().next().unwrap_or("");

    let (status, body) = if first_line.starts_with("GET /health") {
        (
            200,
            serde_json::json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "sessions": session_count.load(Ordering::Relaxed),
            }),
        )
    } else {
        (404, serde_json::json!({ "error": "not found" }))
    };

    let body_str = serde_json::to_string(&body).unwrap();
    let response = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
        if status == 200 { "OK" } else { "Not Found" },
        body_str.len(),
    );

    writer.write_all(response.as_bytes()).await?;
    writer.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use codape_commands::CommandContext;
    use codape_commands::registry::{CommandResult, SlashCommand};

    fn server_with_keys() -> DaemonServer {
        DaemonServer::with_config(ServerConfig {
            valid_keys: vec!["key1".to_string(), "key2".to_string()],
            allow_anonymous: false,
            idle_timeout: Duration::from_secs(1),
            max_sessions: 10,
            rate_limit_per_minute: 100,
            health_port: None,
            persist_path: None,
            workspace: None,
            permission_mode: None,
        })
    }

    #[test]
    fn authenticate_with_valid_key() {
        let mut server = server_with_keys();
        let id = server.authenticate("key1").unwrap();
        assert!(id.starts_with("sess_"));
        let session = server.get_session(&id).unwrap();
        assert!(session.authenticated);
        assert_eq!(session.auth_token, "key1");
    }

    #[test]
    fn authenticate_with_invalid_key() {
        let mut server = server_with_keys();
        let err = server.authenticate("badkey").unwrap_err();
        // Both halves of the reply, pinned together: what a person reads and what
        // a client branches on. A wording change here is a wire change there.
        assert_eq!(err, AuthFailure::InvalidApiKey);
        assert_eq!(err.code(), "unauthorized");
        assert_eq!(err.to_string(), "invalid API key");
    }

    #[test]
    fn authenticate_rejects_an_empty_token_when_keys_are_configured() {
        // `CODAPE_API_KEYS="k1,"` used to leave an empty string among the
        // valid keys, and the auth message omits the token as `""` — so a
        // trailing comma authenticated anyone. The list is now built the way
        // `ServiceAuth` builds it (trimmed, empties dropped), and an empty
        // token never matches.
        let mut server = DaemonServer::with_config(ServerConfig {
            valid_keys: vec!["key1".to_string(), String::new()],
            allow_anonymous: false,
            idle_timeout: Duration::from_secs(1),
            max_sessions: 10,
            rate_limit_per_minute: 100,
            health_port: None,
            persist_path: None,
            workspace: None,
            permission_mode: None,
        });
        assert_eq!(
            server.authenticate("").unwrap_err(),
            AuthFailure::EmptyApiKey
        );
        assert_eq!(
            server.authenticate("  ").unwrap_err(),
            AuthFailure::EmptyApiKey
        );
        // The real key still works, and the empty entry was dropped rather
        // than becoming an all-accepting candidate.
        assert!(server.authenticate("key1").is_ok());
    }

    #[test]
    fn unconfigured_server_refuses_every_token() {
        // No keys and no explicit opt-in: this used to accept anyone who could
        // reach the port.
        let mut server = DaemonServer::new();
        let err = server.authenticate("anything").unwrap_err();
        assert_eq!(err, AuthFailure::Unconfigured);
        assert!(err.to_string().contains("no API keys"), "{err}");
        assert!(server.get_session("sess_1").is_none());
    }

    #[test]
    fn anonymous_access_is_an_explicit_opt_in() {
        let mut server = DaemonServer::with_config(ServerConfig {
            valid_keys: Vec::new(),
            allow_anonymous: true,
            idle_timeout: Duration::from_secs(1),
            max_sessions: 10,
            rate_limit_per_minute: 100,
            health_port: None,
            persist_path: None,
            workspace: None,
            permission_mode: None,
        });
        let id = server.authenticate("anything").unwrap();
        assert!(server.get_session(&id).is_some());
    }

    /// Ids must not be reused: a counter derived from `sessions.len()` repeats
    /// after a removal and overwrites a live session.
    #[test]
    fn session_ids_survive_a_removal() {
        let mut server = DaemonServer::with_config(ServerConfig {
            valid_keys: Vec::new(),
            allow_anonymous: true,
            idle_timeout: Duration::from_secs(1),
            max_sessions: 10,
            rate_limit_per_minute: 100,
            health_port: None,
            persist_path: None,
            workspace: None,
            permission_mode: None,
        });
        let first = server.authenticate("a").unwrap();
        let second = server.authenticate("b").unwrap();
        assert_ne!(first, second);

        assert!(server.disconnect(&first));

        let third = server.authenticate("c").unwrap();
        assert_ne!(third, second, "a removed session's id must not be reused");
        assert!(
            server.get_session(&second).is_some(),
            "the live session must not be overwritten"
        );
    }

    /// Restored rows already own their ids, so the first new auth must continue
    /// past them instead of handing out `sess_1` again and overwriting one.
    #[test]
    fn restored_sessions_advance_the_session_id_counter() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "codape_session_restore_{}_{nanos}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        {
            let mut store = crate::persistence::SessionStore::open(&path).unwrap();
            for id in ["sess_1", "sess_9"] {
                store
                    .save(&crate::persistence::PersistedSession {
                        id: id.to_string(),
                        token_fingerprint: "fingerprint".into(),
                        created_at: "2026-01-01T00:00:00Z".into(),
                        last_activity: "2026-01-01T00:00:00Z".into(),
                    })
                    .unwrap();
            }
        }

        let mut server = DaemonServer::with_config(ServerConfig {
            valid_keys: vec!["key1".to_string()],
            allow_anonymous: false,
            idle_timeout: Duration::from_secs(3600),
            max_sessions: 10,
            rate_limit_per_minute: 100,
            health_port: None,
            persist_path: Some(path.clone()),
            workspace: None,
            permission_mode: None,
        });

        assert!(server.get_session("sess_9").is_some(), "rows were restored");

        let id = server.authenticate("key1").unwrap();
        assert_eq!(id, "sess_10", "the counter must resume past restored ids");
        assert!(
            server.get_session("sess_1").is_some(),
            "the restored session must not be overwritten"
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn cleanup_removes_idle_sessions() {
        let mut server = DaemonServer::with_config(ServerConfig {
            valid_keys: Vec::new(),
            allow_anonymous: true,
            idle_timeout: Duration::from_millis(50),
            max_sessions: 10,
            rate_limit_per_minute: 100,
            health_port: None,
            persist_path: None,
            workspace: None,
            permission_mode: None,
        });
        let id = server.authenticate("tok").unwrap();
        // Wait for timeout
        std::thread::sleep(Duration::from_millis(60));
        let removed = server.cleanup_idle();
        assert_eq!(removed, vec![id]);
        assert_eq!(server.session_count(), 0);
    }

    #[test]
    fn record_activity_prevents_cleanup() {
        let mut server = DaemonServer::with_config(ServerConfig {
            valid_keys: Vec::new(),
            allow_anonymous: true,
            idle_timeout: Duration::from_millis(50),
            max_sessions: 10,
            rate_limit_per_minute: 100,
            health_port: None,
            persist_path: None,
            workspace: None,
            permission_mode: None,
        });
        let id = server.authenticate("tok").unwrap();
        // Activity right before timeout
        std::thread::sleep(Duration::from_millis(30));
        server.record_activity(&id);
        std::thread::sleep(Duration::from_millis(30));
        let removed = server.cleanup_idle();
        assert!(removed.is_empty());
        assert_eq!(server.session_count(), 1);
    }

    #[test]
    fn max_sessions_enforced() {
        let mut server = DaemonServer::with_config(ServerConfig {
            valid_keys: Vec::new(),
            allow_anonymous: true,
            idle_timeout: Duration::from_secs(3600),
            max_sessions: 2,
            rate_limit_per_minute: 100,
            health_port: None,
            persist_path: None,
            workspace: None,
            permission_mode: None,
        });
        server.authenticate("a").unwrap();
        server.authenticate("b").unwrap();
        let err = server.authenticate("c").unwrap_err();
        assert_eq!(err, AuthFailure::MaxSessions);
    }

    #[test]
    fn disconnect_removes_session() {
        let mut server = server_with_keys();
        let id = server.authenticate("key1").unwrap();
        assert!(server.disconnect(&id));
        assert!(!server.disconnect(&id)); // already gone
        assert_eq!(server.session_count(), 0);
    }

    #[test]
    fn list_sessions() {
        let mut server = server_with_keys();
        server.authenticate("key1").unwrap();
        server.authenticate("key2").unwrap();
        let sessions = server.list_sessions();
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn token_bucket_allows_burst_then_limits() {
        // 5 tokens, refill 1/sec
        let mut bucket = TokenBucket::new(5, 1.0);
        // Should allow 5 consumes
        for _ in 0..5 {
            assert!(bucket.try_consume());
        }
        // 6th should fail (no time elapsed)
        assert!(!bucket.try_consume());
    }

    #[test]
    fn token_bucket_refills_over_time() {
        let mut bucket = TokenBucket::new(10, 100.0); // fast refill for test
        // Drain all tokens
        for _ in 0..10 {
            assert!(bucket.try_consume());
        }
        assert!(!bucket.try_consume());
        // Wait a bit for refill
        std::thread::sleep(Duration::from_millis(50));
        // Should have refilled enough tokens
        assert!(bucket.try_consume());
    }

    #[test]
    fn protocol_serialize_query_request() {
        let req = WsRequest {
            id: "req_1".to_string(),
            kind: WsRequestKind::Query {
                content: "hello".to_string(),
            },
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("req_1"));
        assert!(json.contains("hello"));
        assert!(json.contains("query"));
    }

    #[test]
    fn protocol_serialize_query_response() {
        let resp = WsResponse {
            id: "req_1".to_string(),
            kind: WsResponseKind::QueryOk {
                content: "hi back".to_string(),
            },
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("query_ok"));
        assert!(json.contains("hi back"));
    }

    #[test]
    fn protocol_serialize_error_response() {
        let resp = WsResponse::error("req_1", "bad_request", "invalid JSON");
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("error"));
        assert!(json.contains("bad_request"));
        assert!(json.contains("invalid JSON"));
    }

    #[test]
    fn protocol_serialize_event() {
        let evt = WsEvent::SessionReady {
            session_id: "sess_1".to_string(),
            permission_mode: Some("plan".to_string()),
        };
        let json = serde_json::to_string(&evt).unwrap();
        assert!(json.contains("session_ready"));
        assert!(json.contains("sess_1"));
        assert!(json.contains("\"permission_mode\":\"plan\""));
    }

    #[test]
    fn protocol_deserialize_query_request() {
        let json = r#"{"id":"r1","type":"query","content":"test"}"#;
        let req: WsRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.id, "r1");
        match req.kind {
            WsRequestKind::Query { content } => assert_eq!(content, "test"),
            _ => panic!("expected Query variant"),
        }
    }

    #[test]
    fn protocol_deserialize_ping_request() {
        let json = r#"{"id":"r2","type":"ping"}"#;
        let req: WsRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.id, "r2");
        assert!(matches!(req.kind, WsRequestKind::Ping));
    }

    fn test_connection() -> Connection {
        let mut registry = CommandRegistry::new();
        register_all_commands(&mut registry);
        // No production command is non-interactive *and* remote-forbidden, so
        // without this one the role filter would be untestable: every command
        // the non-interactive filter lets through is also remote-safe, and a
        // test would pass whether or not the role was consulted at all.
        registry.register(SlashCommand::local(
            "bridge-only",
            "a command a remote session may not have",
            true,
            false,
            true,
            Arc::new(|_ctx: &CommandContext, _args: &[String]| CommandResult::success("ok")),
        ));
        Connection {
            config: ServerConfig::default(),
            shared: Arc::new(parking_lot::Mutex::new(Shared::default())),
            session_count_atomic: Arc::new(AtomicUsize::new(0)),
            engine_factory: None,
            commands: Arc::new(registry),
        }
    }

    #[test]
    fn a_remote_session_resolves_only_read_only_shell_commands() {
        let connection = test_connection();

        assert!(
            connection
                .resolve_command(SessionRole::Remote, "ls -la")
                .is_ok()
        );
        assert!(
            connection
                .resolve_command(SessionRole::Remote, "git status")
                .is_ok()
        );

        for refused in ["rm -rf /", "sudo ls", "curl http://evil", "mkdir x"] {
            let denied = connection.resolve_command(SessionRole::Remote, refused);
            assert_eq!(
                denied.unwrap_err().0,
                "command_not_allowed",
                "{refused} should not resolve for a remote session"
            );
        }
    }

    #[test]
    fn a_bridge_session_may_write_but_not_destroy() {
        let connection = test_connection();

        assert!(
            connection
                .resolve_command(SessionRole::Bridge, "mkdir x")
                .is_ok()
        );
        assert!(
            connection
                .resolve_command(SessionRole::Bridge, "cargo build")
                .is_ok()
        );
        assert!(
            connection
                .resolve_command(SessionRole::Bridge, "rm -rf /")
                .is_err()
        );
    }

    #[test]
    fn a_slash_command_must_be_available_to_the_role() {
        let connection = test_connection();

        // `/clear` is flagged remote-safe and bridge-safe, so both roles see it.
        let (command, _) = connection
            .resolve_command(SessionRole::Remote, "/clear")
            .expect("/clear should resolve for a remote session");
        assert_eq!(command, "clear");
        assert!(
            connection
                .resolve_command(SessionRole::Bridge, "/clear")
                .is_ok()
        );

        // `/heapdump` is non-interactive-safe in no sense, so neither role sees
        // it — this is the non-interactive filter, not the role filter.
        for role in [SessionRole::Remote, SessionRole::Bridge] {
            assert_eq!(
                connection.resolve_command(role, "/heapdump").unwrap_err().0,
                "command_not_allowed"
            );
        }

        // Non-interactive but not remote-safe: the role filter, on its own.
        assert_eq!(
            connection
                .resolve_command(SessionRole::Remote, "/bridge-only")
                .unwrap_err()
                .0,
            "command_not_allowed",
            "a remote session got a command that is not remote-safe"
        );
        assert!(
            connection
                .resolve_command(SessionRole::Bridge, "/bridge-only")
                .is_ok()
        );

        // Remote-safe but not bridge-safe: the other direction.
        assert!(
            connection
                .resolve_command(SessionRole::Remote, "/bridge-kick")
                .is_ok()
        );
        assert_eq!(
            connection
                .resolve_command(SessionRole::Bridge, "/bridge-kick")
                .unwrap_err()
                .0,
            "command_not_allowed",
            "a bridge session got a command that is not bridge-safe"
        );
    }

    #[test]
    fn an_empty_command_resolves_to_nothing() {
        let connection = test_connection();
        assert_eq!(
            connection
                .resolve_command(SessionRole::Remote, "   ")
                .unwrap_err()
                .0,
            "empty_command"
        );
    }

    #[test]
    fn the_auth_message_may_name_a_role() {
        let json = r#"{"token":"k","role":"bridge"}"#;
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let role = value
            .get("role")
            .and_then(|r| serde_json::from_value::<SessionRole>(r.clone()).ok())
            .unwrap_or_default();
        assert_eq!(role, SessionRole::Bridge);
        assert_eq!(role.safety_level(), crate::filter::SafetyLevel::Bridge);
    }

    #[test]
    fn a_session_without_a_role_is_remote() {
        let mut server = server_with_keys();
        let id = server.authenticate("key1").unwrap();
        assert_eq!(server.get_session(&id).unwrap().role, SessionRole::Remote);
    }

    #[test]
    fn a_session_can_open_as_a_bridge() {
        let mut server = server_with_keys();
        let id = server.authenticate_as("key1", SessionRole::Bridge).unwrap();
        assert_eq!(server.get_session(&id).unwrap().role, SessionRole::Bridge);
    }

    /// The conversation is the session's, not the connection's: dropping the
    /// socket leaves the session detached, and the same id can be taken up
    /// again. Before this, `disconnect` deleted the session on hangup, so a
    /// network blip cost the history.
    #[test]
    fn a_detached_session_takes_its_next_connection() {
        let mut server = server_with_keys();
        let id = server.authenticate("key1").unwrap();
        // Authenticating attaches the session to that connection.
        assert_eq!(
            server.shared.lock().attach(&id, "key1").unwrap_err(),
            AttachFailure::Busy
        );

        server.shared.lock().detach(&id);
        assert!(!server.get_session(&id).unwrap().attached);
        server.shared.lock().attach(&id, "key1").unwrap();
        assert!(server.get_session(&id).unwrap().attached);
        // Reattaching is not a new session: the slot count did not move.
        assert_eq!(server.session_count(), 1);
    }

    /// A session id is not a credential. Two clients holding different valid
    /// keys must not read each other's conversation, and the reply for "not
    /// yours" is the reply for "no such session" so the check cannot be used
    /// to enumerate ids.
    #[test]
    fn another_keys_token_cannot_take_over_a_session() {
        let mut server = server_with_keys();
        let id = server.authenticate("key1").unwrap();
        server.shared.lock().detach(&id);
        assert_eq!(
            server.shared.lock().attach(&id, "key2").unwrap_err(),
            AttachFailure::Unknown
        );
        // The refusal left the session alone: its own token still attaches.
        server.shared.lock().attach(&id, "key1").unwrap();
    }

    /// A client's cached id from a sweeped-away session must not wedge its
    /// reconnect: an unknown id is reported, and the caller starts fresh.
    #[test]
    fn an_unknown_id_is_not_reattachable() {
        let server = server_with_keys();
        assert_eq!(
            server
                .shared
                .lock()
                .attach("sess_gone", "key1")
                .unwrap_err(),
            AttachFailure::Unknown
        );
    }

    /// A declared surface is what a mod sees, so the parse has to be tested on the
    /// inputs that arrive from arbitrary clients, not only the good one.
    #[test]
    fn an_auth_frame_declares_its_surface_and_invalid_ones_fall_back_to_web() {
        use codape_core::surface::SurfaceId;
        assert_eq!(resolve_surface(Some("ide")).id.as_str(), SurfaceId::IDE);
        assert_eq!(
            resolve_surface(Some("  desktop ")).id.as_str(),
            SurfaceId::DESKTOP
        );
        // A host may name itself something this repository has never heard of; the
        // id is a name, not an enum, and mods branch on the string.
        assert_eq!(resolve_surface(Some("my-app")).id.as_str(), "my-app");
        // Absent, blank and unusable spellings all mean the same thing to the
        // daemon: it does not know, so it says the honest default.
        for declared in [
            None,
            Some(""),
            Some("   "),
            Some("Web App"),
            Some("a/b"),
            Some("has space"),
        ] {
            let surface = resolve_surface(declared);
            assert_eq!(
                surface.id.as_str(),
                SurfaceId::WEB,
                "{declared:?} should fall back to web"
            );
        }
    }

    /// Capabilities are the transport's claim, never the client's: the auth frame
    /// has no field for them, so a host cannot make a mod draw a pointer affordance
    /// the socket will never carry.
    #[test]
    fn a_served_session_reports_the_daemons_own_capabilities() {
        let surface = resolve_surface(Some("desktop"));
        assert!(
            surface.capabilities.interactive,
            "a press crosses the socket"
        );
        assert!(
            !surface.capabilities.mouse,
            "no pointer event crosses the socket: {:?}",
            surface.capabilities
        );
        assert!(!surface.capabilities.images, "no image crosses the socket");
    }

    /// The engine request carries the surface into the mod runtime at build time.
    #[test]
    fn an_unbuilt_request_defaults_to_the_served_surface() {
        let request = codape_session::engine_factory::EngineRequest::default();
        assert_eq!(
            request.surface.id.as_str(),
            codape_core::surface::SurfaceId::WEB
        );
        assert!(request.surface.capabilities.interactive);
        assert!(!request.surface.capabilities.mouse);
    }

    /// Detaching a session that is already gone is not an error: the idle
    /// sweep can win the race against a connection closing.
    #[test]
    fn detaching_a_gone_session_is_harmless() {
        let server = server_with_keys();
        server.shared.lock().detach("sess_gone");
    }
}
