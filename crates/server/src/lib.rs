//! Codape daemon server — WebSocket sessions and SDK structured I/O.

#![warn(missing_docs)]

pub mod auth;
pub mod control_plane;
pub mod filter;
pub mod gateway;
pub mod persistence;
pub mod schema;
pub mod session;
pub mod teleport;

pub use auth::{
    AuthError, LISTEN_HOST_ENV, SERVICE_TOKENS_ENV, ServiceAuth, ensure_exposure_is_authenticated,
    exposure_note, is_loopback, resolve_bind_addr,
};
pub use codape_session::engine_factory::{EngineFactory, SessionEngineParts};
pub use control_plane::{
    AssignmentEntry, CapacityReport, ControlPlaneServer, ControlPlaneState, RegisterRequest,
    RegisterResponse,
};
pub use filter::{CommandFilter, SafetyLevel};
pub use gateway::GatewayServer;
pub use persistence::{PersistedSession, SessionStore};
pub use schema::daemon_schema;
pub use session::{
    AttachFailure, AuthFailure, DAEMON_PROTOCOL_VERSION, DaemonServer, PermissionDecision,
    ResumableSession, ServerConfig, Session, SessionInfo, SessionRole, WsAck, WsAuth,
    WsAuthRejected, WsEvent, WsRequest, WsRequestKind, WsResponse, WsResponseKind,
};
