//! The WebSocket wire protocol: request/response/event shapes, the
//! permission decision vocabulary, and the frame builders that turn engine
//! events and permission prompts into JSON frames.

use codape_core::types::EngineEvent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The version of the daemon WebSocket protocol served by this build.
///
/// Negotiated on the auth frame: a client may declare the version it speaks
/// and the server answers with the version in force. Bumped only for changes
/// an attached client cannot ignore — additive frames and optional fields
/// ride on the shape tests, mirroring the stream-json policy in
/// `docs/agent-protocol.md`.
pub const DAEMON_PROTOCOL_VERSION: u32 = 1;

/// Daemon protocol versions this server will speak.
pub const SUPPORTED_DAEMON_VERSIONS: [u32; 1] = [1];

/// The first frame on a daemon WebSocket connection.
///
/// Every field beyond `token` has a default: the auth frame was once
/// `{token}` alone (and a raw token string before that), and a daemon must
/// keep accepting clients written against either.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WsAuth {
    /// The bearer token checked against the server's keys.
    pub token: String,
    /// `bridge` for the bridge-operator role; anything else is `remote`.
    #[serde(default)]
    pub role: Option<String>,
    /// Attach to an existing live session instead of being issued a fresh
    /// one — the reattach of a connection that dropped. Fails `session
    /// busy` when another client holds it, and silently starts fresh when
    /// the id is unknown (a client's cached id must not wedge reconnects).
    #[serde(default)]
    pub session_id: Option<String>,
    /// What the host presenting this session is, as a surface id
    /// (`ide`, `desktop`, `web`, or the host's own `[a-z0-9_-]` name).
    ///
    /// Mods read it as `e.surface`, and it is the only part of a surface's
    /// identity that a client may claim: what the surface *can present* is a fact
    /// about this transport, not about the host, so capabilities never come from
    /// here (see `SERVED_SURFACE_CAPABILITIES` in `codape-session`). A value that
    /// is not a valid id falls back to `web` rather than failing the connection —
    /// the field is a presentation hint, and refusing auth over one would turn a
    /// typo into an outage.
    #[serde(default)]
    pub surface: Option<String>,
    /// The daemon protocol version the client speaks. The server answers
    /// with `protocol_version` in the ack: the version actually in force,
    /// falling back to the server default when the request names one this
    /// build does not know.
    #[serde(default)]
    pub version: Option<u32>,
}

/// The server's reply to an accepted auth frame.
///
/// Typed rather than assembled with `format!` for one reason: it is the first
/// frame a client parses, and the published schema is what a client written in
/// another language validates against. Leaving the reply that announces the
/// protocol version outside that schema is a hole exactly where it costs most — a
/// host that checks every frame rejects the frame that tells it what to check.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WsAck {
    /// The session this connection holds: issued fresh, or the id it reattached to.
    pub session_id: String,
    /// The daemon protocol version in force, after negotiating the version the
    /// client declared against `SUPPORTED_DAEMON_VERSIONS`.
    pub protocol_version: u32,
}

/// The server's reply to a rejected auth frame.
///
/// Typed for the same reason as [`WsAck`], and because the string it replaces
/// interpolated the reason without escaping it. Nothing in the current messages
/// contains a quote, so that part was a latent hazard rather than a live bug — but a
/// frame built by `format!` is one error-message edit away from invalid JSON.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WsAuthRejected {
    /// Why the connection was refused, in prose a host may show its user.
    ///
    /// Stable in wording but not meant to be matched on: that is what `code` is for.
    pub error: String,
    /// What the host should do about it, as a stable name ([`AuthFailure::code`]).
    ///
    /// Without it, `session busy` — a reconnect that has to wait or start elsewhere —
    /// arrives as an indistinguishable authentication failure, and the only thing a
    /// client can do is match on the prose.
    pub code: String,
}

/// Why a connection was refused before it got a session.
///
/// The prose half exists for a person reading a log; the code half exists so a client
/// can branch without parsing that prose. Keeping them in one string is what made a
/// retryable condition (`session busy`) indistinguishable from a credential problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    /// The connection asked to take over a live session another client holds.
    /// Retryable: wait, or start a session of one's own.
    SessionBusy,
    /// A token was required and none arrived.
    EmptyApiKey,
    /// The token is not one of the server's keys.
    InvalidApiKey,
    /// The daemon is at its `max_sessions`.
    MaxSessions,
    /// The daemon has no keys configured and anonymous access is not opted into.
    Unconfigured,
}

impl AuthFailure {
    /// The stable name a client branches on, sent beside the message.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::SessionBusy => "session_busy",
            Self::EmptyApiKey => "empty_api_key",
            Self::InvalidApiKey => "unauthorized",
            Self::MaxSessions => "max_sessions",
            Self::Unconfigured => "unconfigured",
        }
    }
}

impl std::fmt::Display for AuthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SessionBusy => "session busy",
            Self::EmptyApiKey => "empty API key",
            Self::InvalidApiKey => "invalid API key",
            Self::MaxSessions => "max sessions reached",
            Self::Unconfigured => {
                "server has no API keys configured; set one, or enable anonymous                  access explicitly for local development"
            }
        })
    }
}

/// What taking over an existing session can fail with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachFailure {
    /// No such session — or not this token's session. One answer for both, so the
    /// reply cannot be used to enumerate ids: a session id is not a credential.
    Unknown,
    /// The session is live and another connection holds it.
    Busy,
}

/// Client → Server request message.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[allow(missing_docs)]
pub struct WsRequest {
    /// Unique request ID for correlation.
    pub id: String,
    /// Request type.
    #[serde(flatten)]
    pub kind: WsRequestKind,
}

/// Type of client request.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[allow(missing_docs)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsRequestKind {
    /// Send a query/prompt to the assistant.
    Query { content: String },
    /// Enumerate sessions: the live ones with their attach state, and the
    /// transcripts the daemon's workspace can resume.
    ListSessions,
    /// Start a session from a persisted transcript (`list_sessions`'
    /// resumable ids); the ack names the new `session_id`.
    ResumeSession {
        /// The transcript id to resume.
        transcript_id: String,
    },
    /// Press a button a mod drew.
    ///
    /// `id` is the button id from the `mod_ui` frame's element tree. Like the
    /// stream-json `mod_action` frame this answers no request: what the mod's
    /// handler returns arrives as new `mod_ui`/`mod_panel` frames, and `id` here
    /// is the button, not a correlation id.
    ModActivate {
        /// The button id the client pressed.
        ///
        /// Spelled `pressed` rather than `id` because the request envelope
        /// already owns the `id` key: `WsRequestKind` is flattened into
        /// `WsRequest`, and a second `id` would either collide or silently
        /// overwrite the correlation id the client needs back.
        pressed: String,
    },
    /// Interrupt the current query.
    Interrupt,
    /// Ping to keep the connection alive.
    Ping,
    /// Resolve a command the session wants to run.
    ///
    /// `line` is what the client typed: a slash command when it starts with
    /// `/`, a shell command otherwise. The server answers whether the
    /// session's role may run it at all — a command outside the role's
    /// whitelist never resolves.
    Command {
        /// The command line, as typed.
        line: String,
    },
    /// Answer a `permission_request` the server sent.
    ///
    /// `id` is the request id the prompt carried. Until it arrives the
    /// engine is waiting: a client that never answers leaves the turn
    /// paused, and one that disconnects has its pending prompts denied.
    PermissionResponse {
        /// What the person decided.
        decision: PermissionDecision,
    },
    /// Answer an `elicitation_request` the server sent.
    ///
    /// Answers in the engine's own terms: a label chosen from the offered
    /// options, or free text.
    ElicitationResponse {
        /// The chosen option labels.
        #[serde(default)]
        selected: Vec<String>,
        /// Free text the person typed, if any.
        #[serde(default)]
        other_text: Option<String>,
        /// Whether the person declined to answer (cancels the elicitation).
        #[serde(default)]
        cancel: bool,
    },
}

/// One live session as reported by `list_sessions`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionInfo {
    /// The id to attach with on the auth frame.
    pub id: String,
    /// Whether a client currently holds the session's connection slot.
    pub attached: bool,
    /// `remote` or `bridge`.
    pub role: String,
}

/// A transcript the daemon can resume into a session.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResumableSession {
    /// The transcript id to hand to `resume_session`.
    pub id: String,
    /// The session title, when the index knows one.
    #[serde(default)]
    pub title: Option<String>,
    /// Whole seconds since the transcript last saw activity.
    #[serde(default)]
    pub age_secs: i64,
}

/// The surface a connection presents, resolved from what the client declared.
///
/// Unparseable or absent declarations become `web` with the capabilities the
/// daemon knows it has. This is a pure function precisely so the fallback can be
/// tested without a socket: the interesting case is the wrong input.
#[must_use]
pub(super) fn resolve_surface(declared: Option<&str>) -> codape_core::surface::SurfaceDescriptor {
    codape_core::surface::SurfaceDescriptor::new(
        declared
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(codape_core::surface::SurfaceId::WEB),
        codape_session::engine_factory::SERVED_SURFACE_CAPABILITIES,
    )
    .unwrap_or_else(|_| {
        // An id the validator rejected is a client bug worth a log, but refusing a
        // connection over a presentation hint is not.
        tracing::warn!(
            surface = %declared.unwrap_or_default(),
            "invalid surface declaration on the auth frame; serving as web"
        );
        codape_core::surface::SurfaceDescriptor::new(
            codape_core::surface::SurfaceId::WEB,
            codape_session::engine_factory::SERVED_SURFACE_CAPABILITIES,
        )
        .unwrap_or_else(|_| codape_core::surface::SurfaceDescriptor::terminal())
    })
}

/// A client's answer to a permission prompt.
///
/// Serialized as the three decisions a person can make, not as a boolean:
/// "yes, and stop asking for this tool" is a different answer from "yes,
/// once", and flattening them loses the one the person chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    /// Allow this one call.
    Approved,
    /// Allow this tool for the rest of the session.
    ApproveSession,
    /// Refuse the call.
    Denied,
}

/// Server → Client response message.
#[derive(Debug, Serialize, JsonSchema)]
#[allow(missing_docs)]
pub struct WsResponse {
    /// Correlates to the request ID.
    pub id: String,
    /// Response payload.
    #[serde(flatten)]
    pub kind: WsResponseKind,
}

/// Type of server response.
#[derive(Debug, Serialize, JsonSchema)]
#[allow(missing_docs)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsResponseKind {
    /// Successful query response.
    QueryOk { content: String },
    /// Streaming chunk from a query in progress.
    StreamChunk { chunk: String },
    /// Query completed, and why it ended.
    QueryDone {
        /// How the turn finished: `completed`, `token_limit_stop`, and so on.
        /// A truncated or interrupted answer is not the same as a finished one.
        reason: String,
    },
    /// Ping response.
    Pong,
    /// The command resolved, and may run.
    CommandResolved {
        /// The command, as it was resolved.
        command: String,
        /// What the command does.
        description: String,
    },
    /// A tool call started, during the query that requested it.
    ///
    /// Client-side this is what turns a stream of text into a transcript: a
    /// client that only sees `stream_chunk` cannot show that the model ran a
    /// command, only that it said something.
    ToolCallStart {
        /// The tool call identifier, for correlating with the end frame.
        call_id: String,
        /// Tool name.
        name: String,
        /// One-line, safe description of the activity.
        summary: String,
    },
    /// A tool call finished, during the query that requested it.
    ToolCallEnd {
        /// The tool call identifier.
        call_id: String,
        /// The tool's output, and whether it failed.
        // Free-form in the schema: `WireToolResult` lives in codape-core,
        // which does not carry schemars.
        #[schemars(with = "serde_json::Value")]
        result: codape_core::wire_protocol::WireToolResult,
    },
    /// The engine needs a person to allow or refuse a tool call.
    ///
    /// The turn is paused until `permission_response` arrives with this
    /// `request_id`. A client that cannot prompt should answer `denied`
    /// rather than staying silent: silence holds the turn open.
    PermissionRequest {
        /// The id to answer with.
        request_id: String,
        /// Tool name.
        tool: String,
        /// The tool's arguments, so the client can show what is being asked.
        args: serde_json::Value,
        /// Why the permission engine asked instead of deciding.
        reason: String,
        /// Whether "allow for the session" is an option.
        allow_session: bool,
    },
    /// The answer to a `list_sessions` request.
    SessionList {
        /// Live sessions the daemon currently holds.
        sessions: Vec<SessionInfo>,
        /// Transcripts in the daemon's workspace that can be resumed.
        resumable: Vec<ResumableSession>,
    },
    /// Acknowledgement of a `resume_session` request: the freshly created
    /// session, seeded with the transcript's conversation.
    SessionResumed {
        /// The id to attach to (auth with this `session_id`).
        session_id: String,
        /// The transcript the history was seeded from.
        transcript_id: String,
    },
    /// The engine is asking the person to choose or type an answer.
    ///
    /// Produced by the elicitation bus pump (the questions wait on the bus,
    /// the same way permission prompts do); the client answers with an
    /// `elicitation_response` naming `request_id`.
    ElicitationRequest {
        /// The id to answer with.
        request_id: String,
        /// The questions to put to the person.
        // Free-form in the schema: `ElicitationQuestion` lives in
        // codape-core, which does not carry schemars; the stream-json
        // protocol models the same shape in `codape-events`.
        #[schemars(with = "serde_json::Value")]
        questions: Vec<codape_core::elicitation::ElicitationQuestion>,
    },
    /// An advisory message from the engine (degradation warnings, and the like).
    Notification {
        /// The message.
        message: String,
    },
    /// A mod drew a block for this session's transcript.
    ///
    /// The element tree is the same shape the stream-json `system`/`mod_ui`
    /// frame carries (`text` / `box` / `button`, with `button.id` naming what a
    /// `mod_activate` presses), so a surface that renders one renders both.
    ModUi {
        /// The tree to render.
        // Free-form in the schema: `UiElement` lives in codape-core, which does
        // not carry schemars.
        #[schemars(with = "serde_json::Value")]
        elements: Vec<codape_core::ui_protocol::UiElement>,
    },
    /// A mod changed its panels.
    ///
    /// Applied in order to slots the client owns; the update list never
    /// describes the whole panel set, so one mod cannot erase another's slot.
    ModPanel {
        /// The slot changes.
        #[schemars(with = "serde_json::Value")]
        updates: Vec<codape_core::ui_protocol::ModPanelUpdate>,
    },
    /// A `mod_activate` press reached the mod runtime.
    ///
    /// Recorded, not obeyed: the handler may draw anything or nothing. What it
    /// drew arrives as `mod_ui` / `mod_panel` frames.
    ModRecorded {
        /// The button id that was pressed. Named apart from the frame's own
        /// correlation `id`, which the flattened response already carries.
        pressed: String,
    },
    /// A `permission_response` was delivered to the engine.
    ///
    /// Delivered, not obeyed: the engine is still deciding what the call
    /// becomes. This frame says the answer reached the prompt it named, so a
    /// client can tell a mis-addressed answer from an accepted one.
    PermissionRecorded {
        /// What was recorded.
        decision: PermissionDecision,
    },
    /// Error response.
    Error { code: String, message: String },
}

/// Server → Client unsolicited event (not correlated to a request).
#[derive(Debug, Serialize, JsonSchema)]
#[allow(missing_docs)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WsEvent {
    /// Session is ready to receive messages.
    ///
    /// `permission_mode` is the mode this session runs under, spelled the way
    /// `--permissions` takes it (`default`, `accept-edits`, `plan`, `dont-ask`,
    /// `auto`, `bypass-permissions`). A host needs it because the mode decides
    /// whether a prompt can arrive at all: under `plan` or `dont-ask` a tool the
    /// mode refuses is denied without asking, so a surface built to answer
    /// `permission_request` would be waiting for a frame that never comes. The
    /// handshake says `can_use_tool: true` for that case too — the channel is
    /// wired, this run just will not use it — which is why the mode travels
    /// beside it rather than being inferred from it.
    SessionReady {
        session_id: String,
        /// The effective mode, when the daemon was told one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
    },
    /// Warning that the session is approaching idle timeout.
    IdleWarning { message: String },
    /// Session has been closed.
    SessionClosed { reason: String },
    /// Rate limit exceeded.
    RateLimited,
}

impl WsResponse {
    pub(super) fn error(id: &str, code: &str, message: &str) -> Self {
        Self {
            id: id.to_string(),
            kind: WsResponseKind::Error {
                code: code.to_string(),
                message: message.to_string(),
            },
        }
    }

    pub(super) fn pong(id: &str) -> Self {
        Self {
            id: id.to_string(),
            kind: WsResponseKind::Pong,
        }
    }
}

/// The frame an engine event becomes, when it becomes one.
///
/// A `None` is an event with no client-facing shape: the tool-use summary is
/// a renderer hint that rides in front of a `ToolCallStart` carrying the same
/// text, and the remaining engine events are internal bookkeeping. Dropping
/// them here rather than downstream keeps the pump's `select!` loop from
/// growing a match arm per event it never sends.
///
/// `PermissionRequest` is deliberately not here. A session with a
/// confirmation channel never reaches the scheduler's `Ask` branch — the
/// permission engine consumes the decision through the bus before the
/// scheduler sees it — so the event is only ever emitted by a session that
/// *cannot* answer prompts, and forwarding it would offer a client a prompt
/// whose answer nothing is listening for. The bus is where prompts come
/// from; see [`permission_frame`].
pub(super) fn query_frame(id: &str, event: EngineEvent) -> Option<String> {
    let kind = match event {
        EngineEvent::TextDelta(chunk) => WsResponseKind::StreamChunk { chunk },
        EngineEvent::ToolCallStart {
            id: call_id,
            name,
            summary,
            ..
        } => WsResponseKind::ToolCallStart {
            call_id,
            name,
            summary,
        },
        EngineEvent::ToolCallEnd {
            id: call_id,
            result,
        } => WsResponseKind::ToolCallEnd {
            call_id,
            result: codape_core::wire_protocol::WireToolResult::from(result),
        },
        EngineEvent::Notification { message } => WsResponseKind::Notification { message },
        // A mod's tree and its panel changes are part of what a surface renders,
        // so they travel during the query that fired the hook — the same frames
        // an activation answers with (`mod_frames`).
        EngineEvent::ModUi(elements) => WsResponseKind::ModUi { elements },
        EngineEvent::ModPanel(updates) => WsResponseKind::ModPanel { updates },
        // Everything else — compaction bookkeeping, sub-agent events the
        // parent renders — has no frame.
        // Elicitation is framed by the bus pump (`elicitation_frame`), which
        // carries the full questions; the engine event alone has only a
        // message, so it falls here.
        _ => return None,
    };
    serde_json::to_string(&WsResponse {
        id: id.to_string(),
        kind,
    })
    .ok()
}

/// The next permission prompt, for a select loop that must also end when the
/// turn does.
///
/// Resolves to `None` when the session has no channel — or when the channel
/// closes, which is what happens when the engine that owns the sending half
/// goes away. Both cases leave the branch able to resolve, so the loop can
/// re-arm it without spinning on a again.
pub(super) async fn next_prompt(
    confirmations: Option<codape_core::confirmation_bus::ConfirmationBus>,
) -> Option<codape_core::confirmation_bus::ConfirmationRequest> {
    match confirmations {
        Some(bus) => bus.next_request().await,
        None => std::future::pending().await,
    }
}

/// The prompt frame for a request waiting on the confirmation bus.
///
/// The `id` is the query the prompt belongs to, so a client can tie the
/// question to the turn that raised it; `request_id` is what the answer has
/// to name.
pub(super) fn permission_frame(
    query_id: &str,
    request: &codape_core::confirmation_bus::ConfirmationRequest,
) -> Option<String> {
    let args = serde_json::from_str(&request.arguments).unwrap_or(serde_json::Value::Null);
    serde_json::to_string(&WsResponse {
        id: query_id.to_string(),
        kind: WsResponseKind::PermissionRequest {
            request_id: request.id.clone(),
            tool: request.tool_name.clone(),
            args,
            reason: request.reason.clone(),
            allow_session: request.allow_session,
        },
    })
    .ok()
}

/// The bus decision a client's answer means.
///
/// `PermissionDecision` and `ConfirmationResponse` are the same three
/// choices; the conversion is spelled out so a new choice on either side
/// fails to compile here rather than silently becoming "denied".
pub(super) const fn confirmation_response(
    decision: PermissionDecision,
) -> codape_core::confirmation_bus::ConfirmationResponse {
    match decision {
        PermissionDecision::Approved => {
            codape_core::confirmation_bus::ConfirmationResponse::Approved
        }
        PermissionDecision::ApproveSession => {
            codape_core::confirmation_bus::ConfirmationResponse::ApproveSession
        }
        PermissionDecision::Denied => codape_core::confirmation_bus::ConfirmationResponse::Denied,
    }
}

/// The next elicitation question, for a select loop that must also end when
/// the turn does. Resolves to `None` when the session has no elicitation
/// channel, mirroring [`next_prompt`].
pub(super) async fn next_elicitation(
    elicitation: Option<codape_core::elicitation_bus::ElicitationBus>,
) -> Option<codape_core::elicitation_bus::ElicitationRequest> {
    match elicitation {
        Some(bus) => bus.next_request().await,
        None => std::future::pending().await,
    }
}

/// The frames a mod's activation produced, in the order a surface should apply
/// them: the new tree first (a replacement for the block the button sat in), then
/// any panel changes. An activation that drew nothing produces no frame — the
/// press is still acknowledged by [`WsResponseKind::ModRecorded`], which is how a
/// client learns the runtime answered rather than hung.
pub(super) fn mod_frames(
    query_id: &str,
    activation: &codape_core::ui_protocol::ModUiActivation,
) -> Vec<String> {
    let mut frames = Vec::new();
    if !activation.elements.is_empty() {
        frames.push(WsResponse {
            id: query_id.to_string(),
            kind: WsResponseKind::ModUi {
                elements: activation.elements.clone(),
            },
        });
    }
    if !activation.panel_updates.is_empty() {
        frames.push(WsResponse {
            id: query_id.to_string(),
            kind: WsResponseKind::ModPanel {
                updates: activation.panel_updates.clone(),
            },
        });
    }
    frames
        .into_iter()
        .filter_map(|frame| serde_json::to_string(&frame).ok())
        .collect()
}

/// The elicitation frame for a request waiting on the elicitation bus.
pub(super) fn elicitation_frame(
    query_id: &str,
    request: &codape_core::elicitation_bus::ElicitationRequest,
) -> Option<String> {
    serde_json::to_string(&WsResponse {
        id: query_id.to_string(),
        kind: WsResponseKind::ElicitationRequest {
            request_id: request.id.clone(),
            questions: request.questions.clone(),
        },
    })
    .ok()
}

/// The bus result a client's elicitation answer means.
pub(super) fn elicitation_result(
    request_id: &str,
    selected: Vec<String>,
    other_text: Option<String>,
    cancel: bool,
) -> codape_core::elicitation::ElicitationResult {
    if cancel {
        return codape_core::elicitation::ElicitationResult::Cancelled;
    }
    codape_core::elicitation::ElicitationResult::Responded(
        codape_core::elicitation::ElicitationResponse {
            request_id: request_id.to_string(),
            selected,
            other_text,
        },
    )
}
