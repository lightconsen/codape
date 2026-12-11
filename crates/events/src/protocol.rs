//! The line-delimited wire protocol.
//!
//! Exactly one JSON object per line on an output stream (`stdout` for the CLI).
//! The producer is the agent loop; every consumer is **out of process** — an
//! SDK client reading the stream, a desktop/IDE host driving the CLI over the
//! bridge, or the transcript mirror. There is deliberately no in-process
//! registry here: one producer, one serialized output.
//!
//! The five message frame kinds mirror the reference's wire format:
//! [`Assistant`], [`User`], [`System`], [`Result`] and [`StreamEvent`].
//! `System` carries a `subtype` string, `result` carries a `subtype` too, and
//! [`Result`] is the **turn-complete signal** — exactly one per turn, including
//! when the turn failed.
//!
//! On top of those, [`ControlRequest`] and [`ControlResponse`] carry the
//! out-of-band approval exchange: the headless child asks a host whether a
//! tool may run, and the host answers on stdin. They are not turn frames and
//! do not participate in the one-result guard.
//!
//! [`Assistant`]: ProtocolMessage::Assistant
//! [`User`]: ProtocolMessage::User
//! [`System`]: ProtocolMessage::System
//! [`Result`]: ProtocolMessage::Result
//! [`StreamEvent`]: ProtocolMessage::StreamEvent
//! [`ControlRequest`]: ProtocolMessage::ControlRequest
//! [`ControlResponse`]: ProtocolMessage::ControlResponse

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::io::{self, Write};

/// `result` subtypes this crate names explicitly.
///
/// The reference has more; a caller with an exotic termination reason may pass
/// any string, because [`ResultFrame::subtype`] is a `String`.
pub mod result_subtype {
    /// The turn finished normally.
    pub const SUCCESS: &str = "success";
    /// The turn hit its turn limit.
    pub const ERROR_MAX_TURNS: &str = "error_max_turns";
    /// The turn failed while running.
    pub const ERROR_DURING_EXECUTION: &str = "error_during_execution";
    /// The provider cut the answer off at the output ceiling.
    ///
    /// The run is over, but not because the model finished: it ran out of
    /// room. A host that treats this as `success` cannot tell an answer from a
    /// truncated one.
    pub const ERROR_MAX_OUTPUT_TOKENS: &str = "error_max_output_tokens";
    /// The run spent its whole output ceiling and produced nothing.
    ///
    /// Distinct from [`ERROR_MAX_OUTPUT_TOKENS`], which says an answer exists
    /// and was cut short. Here there is no answer to cut: a reasoning model on
    /// a hard step spent every token thinking and emitted no text and no tool
    /// call. The remedies differ — this one wants a larger
    /// `CODAPE_MAX_TOKENS` or a lower reasoning effort, while a truncated
    /// answer usually just wants a shorter answer — which is why a host gets
    /// its own word for it.
    pub const ERROR_NO_OUTPUT: &str = "error_no_output";
    /// The provider's stream died mid-answer and the partial answer was kept.
    ///
    /// Distinct from [`ERROR_DURING_EXECUTION`]: nothing in the run failed.
    /// Distinct from [`ERROR_MAX_OUTPUT_TOKENS`]: the provider never said it
    /// was done, so no ceiling was reached. The text is real and incomplete,
    /// and a host that shows it should say so rather than present it as the
    /// whole answer.
    pub const ERROR_STREAM_INTERRUPTED: &str = "error_stream_interrupted";
    /// The repetitive-tool-call detector ended the run.
    ///
    /// The run stopped on purpose, but the work the model was doing was not
    /// finished and it was not asked to stop.
    pub const ERROR_LOOP_DETECTED: &str = "error_loop_detected";
    /// A signal asked the process to stop while the turn was still running.
    ///
    /// Distinct from [`ERROR_DURING_EXECUTION`]: nothing went wrong inside the
    /// run. It was cut off from outside — by a supervisor's timeout sending
    /// SIGTERM, most often — and the work is incomplete for that reason. A
    /// host that sees this knows the container state is a partial answer, not
    /// a failed one, which `error_during_execution` cannot say.
    pub const INTERRUPTED: &str = "interrupted";
}

/// Subtype of a [`ControlRequestFrame`] that asks whether a tool may run.
pub const CAN_USE_TOOL_SUBTYPE: &str = "can_use_tool";
/// Subtype of an elicitation request (the agent asks the host a question).
pub const ELICITATION_SUBTYPE: &str = "elicitation";
/// Subtype of a successful [`ControlResponseFrame`].
pub const CONTROL_SUCCESS_SUBTYPE: &str = "success";
/// Subtype of a failed [`ControlResponseFrame`].
pub const CONTROL_ERROR_SUBTYPE: &str = "error";

/// Behavior value in a [`ControlResponseBody`] that approves the tool call.
pub const CONTROL_BEHAVIOR_ALLOW: &str = "allow";
/// Behavior value in a [`ControlResponseBody`] that approves the tool for the
/// rest of the session.
pub const CONTROL_BEHAVIOR_ALLOW_SESSION: &str = "allow_session";
/// Behavior value in a [`ControlResponseBody`] that refuses the tool call.
pub const CONTROL_BEHAVIOR_DENY: &str = "deny";
/// Behavior value answering an elicitation with selections/text.
pub const CONTROL_BEHAVIOR_RESPOND: &str = "respond";
/// Behavior value cancelling an elicitation.
pub const CONTROL_BEHAVIOR_CANCEL: &str = "cancel";

/// The version of the line-delimited protocol described by this module.
///
/// It is bumped only for breaking changes: a frame shape a tolerant reader
/// cannot skip, a subtype whose meaning changes, a field removed. Additive
/// changes — a new `system` subtype, a new capability key, a new field that
/// readers already ignore when absent — do not bump this number; they ride
/// on the capability negotiation below.
pub const PROTOCOL_VERSION: u32 = 1;

/// Capability keys of the handshake frame's `capabilities` object.
///
/// A host branches on these, not on the version alone: a key missing from
/// the handshake means this run will not produce the frames or accept the
/// responses the key describes.
pub mod capability {
    /// The agent asks for tool approvals with `control_request` frames on
    /// stdout and reads `control_response` frames from stdin.
    pub const CAN_USE_TOOL: &str = "can_use_tool";
    /// The agent asks interactive questions with `control_request` elicitation
    /// frames and reads the answers from `control_response` frames on stdin.
    pub const ELICITATION: &str = "elicitation";
    /// The agent forwards raw model-API events as `stream_event` frames.
    pub const STREAM_EVENTS: &str = "stream_events";
    /// `tool_use` blocks carry the tool's own input, not just a summary.
    pub const TOOL_INPUT_IN_STREAM: &str = "tool_input_in_stream";
    /// The run emits the element trees and panel updates its mods draw
    /// (`system` frames of subtype `mod_ui` and `mod_panel`), **and** accepts
    /// the host's button presses on stdin as `mod_action` frames.
    ///
    /// The two halves travel together on purpose. Advertising a frame the host
    /// only reads costs nothing, but a host that answers a button the agent
    /// will never route is worse than one that never saw it: without a mod
    /// runtime installed there is no worker to wake, so the press would vanish
    /// silently. A key missing here still means the stream may carry `mod_ui`
    /// frames to render — mods draw whether or not anyone can click — but a
    /// `mod_action` frame will not be acted on.
    pub const MOD_UI: &str = "mod_ui";
}

/// The parameters of the handshake frame a [`MessageSink`] writes before
/// its first content frame.
#[derive(Debug, Clone)]
pub struct Handshake {
    /// The session the stream belongs to; empty when no session exists yet,
    /// the same spelling the content frames use for that case.
    pub session_id: String,
    /// The model the run resolves to, when one is known at sink creation.
    pub model: Option<String>,
    /// Which optional protocol behaviors this run honors, keyed by the names
    /// in [`capability`].
    pub capabilities: Map<String, Value>,
    /// The permission mode the run started in, spelled the way `--permissions`
    /// takes it (`default`, `accept-edits`, `plan`, `dont-ask`, `auto`,
    /// `bypass-permissions`).
    ///
    /// This is not a capability: `can_use_tool` says the approval channel is wired,
    /// and in `plan` or `dont-ask` it is — the run simply refuses a gated tool
    /// without asking, so no frame ever arrives on it. A host that built a prompt
    /// UI needs the mode to know that waiting is not the same as broken.
    /// `None` omits the key rather than guessing.
    pub permission_mode: Option<String>,
}

// ── Frames ──────────────────────────────────────────────────────────────

/// One frame of the line-delimited protocol.
///
/// Serialized with a `type` discriminant spelled the way the reference spells
/// it: `assistant`, `user`, `system`, `result`, `stream_event`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProtocolMessage {
    /// A complete assistant message (one model step's worth of content).
    Assistant(AssistantFrame),
    /// A message injected on the user's behalf — queued user input, or the
    /// `tool_result` blocks the harness sends back to the model.
    User(UserFrame),
    /// A system notice. The `subtype` says which kind.
    System(SystemFrame),
    /// The turn-complete frame. Emitted exactly once per turn.
    Result(ResultFrame),
    /// A raw streaming event forwarded from the model API, unmodified.
    StreamEvent(StreamEventFrame),
    /// A tool-approval request from the agent to its host.
    ///
    /// This is the producer half of the out-of-band control channel: the
    /// agent stops waiting on the tool and asks the host, which answers with a
    /// [`ProtocolMessage::ControlResponse`] on stdin.
    ControlRequest(ControlRequestFrame),
    /// A host's answer to a [`ProtocolMessage::ControlRequest`].
    ///
    /// This frame travels in the opposite direction from every other frame in
    /// the enum: the host writes it to the agent's stdin.
    ControlResponse(ControlResponseFrame),
    /// A host's press of a button a mod drew.
    ///
    /// Unlike a control response this answers no request: the tree that showed
    /// the button arrived earlier as a `system` / `mod_ui` frame, and what the
    /// activation returns arrives the same way — as new `mod_ui` and
    /// `mod_panel` frames, never as a reply to this line. That is why it is its
    /// own frame type rather than a third `control_request` subtype, which
    /// would promise a request the agent is waiting on. It too travels
    /// host-to-agent, on stdin, under the `mod_ui` capability.
    ModAction(ModActionFrame),
}

impl ProtocolMessage {
    /// Serialize this frame as **exactly one line**.
    ///
    /// The returned string contains no unescaped newline: a payload containing
    /// `\n` is JSON-escaped by the serializer, so the only newline present is
    /// the trailing record separator. Write this to the sink verbatim.
    ///
    /// # Panics
    ///
    /// Never in practice: every field of every frame is JSON-serializable, and
    /// `serde_json` cannot fail to serialize it. The panic is a programming
    /// guard, not a runtime path.
    #[must_use]
    pub fn to_line(&self) -> String {
        let mut line =
            serde_json::to_string(self).expect("protocol frames are always serializable");
        debug_assert!(
            !line.contains('\n') && !line.contains('\r'),
            "serializer emitted a raw newline; the protocol requires one line per frame"
        );
        line.push('\n');
        line
    }

    /// The frame's `type` discriminant (`"assistant"`, `"user"`, …).
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Assistant(_) => "assistant",
            Self::User(_) => "user",
            Self::System(_) => "system",
            Self::Result(_) => "result",
            Self::StreamEvent(_) => "stream_event",
            Self::ControlRequest(_) => "control_request",
            Self::ControlResponse(_) => "control_response",
            Self::ModAction(_) => "mod_action",
        }
    }

    /// The `subtype`, for the frames that carry one (`system`, `result`).
    // Not `const`: reading a `String` as `&str` is not const-callable.
    #[allow(clippy::missing_const_for_fn)]
    #[must_use]
    pub fn subtype(&self) -> Option<&str> {
        match self {
            Self::System(frame) => Some(&frame.subtype),
            Self::Result(frame) => Some(&frame.subtype),
            _ => None,
        }
    }

    /// Whether this is the turn-complete frame.
    #[must_use]
    pub const fn is_result(&self) -> bool {
        matches!(self, Self::Result(_))
    }
}

/// An `assistant` frame: the model's message plus the routing fields the host
/// needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AssistantFrame {
    /// The model message.
    pub message: MessageBody,
    /// Set when this message came from a sub-agent's tool call, so the host
    /// can nest it under the right tool use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    /// The session this message belongs to.
    pub session_id: String,
}

/// A `user` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UserFrame {
    /// The user-side message (usually `tool_result` blocks).
    pub message: MessageBody,
    /// See [`AssistantFrame::parent_tool_use_id`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    /// The session this message belongs to.
    pub session_id: String,
}

/// The `message` object shared by assistant and user frames.
///
/// `content` is a list of content blocks. Block types are a large union in the
/// reference and are **not** modelled here: this crate carries blocks as raw
/// JSON and provides [`text_block`], [`tool_use_block`] and
/// [`tool_result_block`] constructors for the three it emits. Anything else
/// round-trips untouched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MessageBody {
    /// `"assistant"` or `"user"`.
    pub role: String,
    /// Content blocks, passed through unmodelled.
    pub content: Vec<Value>,
    /// Message-level fields this crate does not model (`id`, `model`,
    /// `usage`, `stop_reason`, …), preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl MessageBody {
    /// Build an assistant message body.
    #[must_use]
    pub fn assistant(content: Vec<Value>) -> Self {
        Self {
            role: "assistant".into(),
            content,
            extra: Map::new(),
        }
    }

    /// Build a user message body.
    #[must_use]
    pub fn user(content: Vec<Value>) -> Self {
        Self {
            role: "user".into(),
            content,
            extra: Map::new(),
        }
    }

    /// Attach an unmodelled message-level field.
    #[must_use]
    pub fn with_extra(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra.insert(key.into(), value);
        self
    }
}

/// A `system` frame.
///
/// The reference defines 64 `system` subtypes and their payloads differ
/// entirely. This crate models the two fields every system frame shares — the
/// `subtype` discriminant and the session id — and passes the rest through
/// in [`SystemFrame::data`] rather than copying a list it cannot keep in sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SystemFrame {
    /// The subtype discriminant (`"init"`, `"compact_boundary"`, …).
    pub subtype: String,
    /// The session this notice belongs to.
    pub session_id: String,
    /// Subtype-specific fields, unmodelled and preserved verbatim.
    #[serde(flatten)]
    pub data: Map<String, Value>,
}

impl SystemFrame {
    /// Build the handshake frame: the first line a host reads, declaring the
    /// protocol version and the capabilities this run honors.
    ///
    /// The frame is deliberately boring JSON — a version integer, a model
    /// string, a flat capability map — so a host can parse it before it has
    /// any typed model of the rest of the stream.
    #[must_use]
    pub fn init(handshake: &Handshake) -> Self {
        let mut data = Map::new();
        data.insert("protocol_version".into(), Value::from(PROTOCOL_VERSION));
        if let Some(model) = &handshake.model {
            data.insert("model".into(), Value::String(model.clone()));
        }
        if let Some(mode) = &handshake.permission_mode {
            data.insert("permission_mode".into(), Value::String(mode.clone()));
        }
        data.insert(
            "capabilities".into(),
            Value::Object(handshake.capabilities.clone()),
        );
        Self {
            subtype: "init".into(),
            session_id: handshake.session_id.clone(),
            data,
        }
    }
}

/// The `result` frame: the turn-complete signal.
///
/// Emitted exactly once per turn, including when the turn failed. Treat
/// receiving it as the end of the turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResultFrame {
    /// The termination reason, e.g. [`result_subtype::SUCCESS`].
    pub subtype: String,
    /// Whether the turn is an error. `true` for every subtype except
    /// [`result_subtype::SUCCESS`].
    pub is_error: bool,
    /// Wall-clock duration of the turn, in milliseconds.
    pub duration_ms: u64,
    /// Number of model turns consumed.
    pub num_turns: u32,
    /// The session that just completed a turn.
    pub session_id: String,
    /// The final assistant text, when the turn produced one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Subtype-specific fields this crate does not model (`usage`,
    /// `total_cost_usd`, …), preserved verbatim.
    #[serde(flatten)]
    pub data: Map<String, Value>,
}

impl ResultFrame {
    /// A successful turn.
    #[must_use]
    pub fn success(
        session_id: impl Into<String>,
        result: impl Into<String>,
        duration_ms: u64,
        num_turns: u32,
    ) -> Self {
        Self {
            subtype: result_subtype::SUCCESS.into(),
            is_error: false,
            duration_ms,
            num_turns,
            session_id: session_id.into(),
            result: Some(result.into()),
            data: Map::new(),
        }
    }

    /// A failed turn.
    #[must_use]
    pub fn error(
        session_id: impl Into<String>,
        subtype: impl Into<String>,
        duration_ms: u64,
        num_turns: u32,
    ) -> Self {
        Self {
            subtype: subtype.into(),
            is_error: true,
            duration_ms,
            num_turns,
            session_id: session_id.into(),
            result: None,
            data: Map::new(),
        }
    }
}

/// A `stream_event` frame: one raw model streaming event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StreamEventFrame {
    /// The raw streaming event, unmodified.
    pub event: Value,
    /// See [`AssistantFrame::parent_tool_use_id`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    /// The session this event belongs to.
    pub session_id: String,
}

// ── Control frames ──────────────────────────────────────────────────────

/// A `control_request` frame: the agent asks its host to approve a tool call.
///
/// Unlike the other frames, this one is a question: the turn does not proceed
/// until the host writes a [`ControlResponseFrame`] back on stdin. A host that
/// never answers leaves the turn waiting — there is deliberately no timeout,
/// because a timeout would turn a slow person into a silent denial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ControlRequestFrame {
    /// Correlates the answer with this request. The agent generates it; the
    /// host must echo it on the response.
    pub request_id: String,
    /// The request body: a tool approval or an elicitation question.
    pub request: ControlRequestBody,
}

/// The body of a [`ControlRequestFrame`], tagged by `subtype`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum ControlRequestBody {
    /// A tool approval request (`can_use_tool`).
    CanUseTool(CanUseToolRequest),
    /// An interactive question (`elicitation`).
    Elicitation(ElicitationRequest),
}

/// The `elicitation` body of a [`ControlRequestFrame`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ElicitationRequest {
    /// The questions to put to the host.
    pub questions: Vec<ElicitationQuestion>,
}

/// One elicitation question, as it crosses the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ElicitationQuestion {
    /// The question text.
    pub question: String,
    /// A short stable label correlating the answer with this question.
    pub header: String,
    /// The offered choices.
    pub options: Vec<ElicitationOption>,
    /// Whether more than one option may be selected.
    #[serde(default)]
    pub multi_select: bool,
}

/// One offered choice in an elicitation question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ElicitationOption {
    /// The choice label.
    pub label: String,
    /// A longer description of the choice.
    #[serde(default)]
    pub description: String,
}

/// The `can_use_tool` body of a [`ControlRequestFrame`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CanUseToolRequest {
    /// Name of the tool that wants to run.
    pub tool_name: String,
    /// The tool's input, exactly as the model produced it.
    pub input: Value,
    /// Why the tool needs approval.
    #[serde(default)]
    pub reason: String,
    /// Whether the host may answer "approve for the rest of the session".
    #[serde(default)]
    pub allow_session: bool,
}

impl ControlRequestFrame {
    /// Build a `can_use_tool` request.
    #[must_use]
    pub fn can_use_tool(
        request_id: impl Into<String>,
        tool_name: impl Into<String>,
        input: Value,
        reason: impl Into<String>,
        allow_session: bool,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            request: ControlRequestBody::CanUseTool(CanUseToolRequest {
                tool_name: tool_name.into(),
                input,
                reason: reason.into(),
                allow_session,
            }),
        }
    }

    /// Build an `elicitation` request carrying the questions to put to the host.
    #[must_use]
    pub fn elicitation(request_id: impl Into<String>, questions: Vec<ElicitationQuestion>) -> Self {
        Self {
            request_id: request_id.into(),
            request: ControlRequestBody::Elicitation(ElicitationRequest { questions }),
        }
    }

    /// The `can_use_tool` body, if this request is a tool approval.
    #[must_use]
    pub const fn as_can_use_tool(&self) -> Option<&CanUseToolRequest> {
        match &self.request {
            ControlRequestBody::CanUseTool(body) => Some(body),
            ControlRequestBody::Elicitation(_) => None,
        }
    }

    /// The `elicitation` body, if this request is a question.
    #[must_use]
    pub const fn as_elicitation(&self) -> Option<&ElicitationRequest> {
        match &self.request {
            ControlRequestBody::Elicitation(body) => Some(body),
            ControlRequestBody::CanUseTool(_) => None,
        }
    }

    /// Serialize as exactly one line, including the `type` discriminant.
    #[must_use]
    pub fn to_line(&self) -> String {
        ProtocolMessage::ControlRequest(self.clone()).to_line()
    }

    /// Parse one protocol line and require it to be a `can_use_tool` request.
    ///
    /// # Errors
    ///
    /// Returns [`ControlFrameError`] for malformed JSON, a different frame
    /// type, or a request subtype other than `can_use_tool`.
    pub fn parse_line(line: &str) -> Result<Self, ControlFrameError> {
        let message: ProtocolMessage = serde_json::from_str(line)?;
        match message {
            ProtocolMessage::ControlRequest(frame) => Ok(frame),
            other => Err(ControlFrameError::WrongType {
                expected: "control_request",
                actual: other.kind(),
            }),
        }
    }

    /// Parse a line and require it to be a `can_use_tool` request.
    ///
    /// # Errors
    ///
    /// [`ControlFrameError`] for malformed JSON, a different frame type, or an
    /// elicitation request rather than a tool approval.
    pub fn parse_can_use_tool_line(line: &str) -> Result<Self, ControlFrameError> {
        let frame = Self::parse_line(line)?;
        if frame.as_can_use_tool().is_none() {
            return Err(ControlFrameError::UnexpectedSubtype(
                ELICITATION_SUBTYPE.to_string(),
            ));
        }
        Ok(frame)
    }
}

/// A host's press of a mod's button, on stdin.
///
/// `id` is the button id as the mod named it in `$.ui.button(label, id)`. An id
/// no handler is registered for is ignored by the runtime — a host that guesses
/// presses nothing — so this frame carries no correlation id and expects no
/// answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModActionFrame {
    /// The button id the host pressed.
    pub id: String,
}

impl ModActionFrame {
    /// Parse one stdin line, requiring it to be a `mod_action` frame.
    ///
    /// # Errors
    ///
    /// [`ControlFrameError`] for malformed JSON or a different frame type.
    pub fn parse_line(line: &str) -> Result<Self, ControlFrameError> {
        let message: ProtocolMessage = serde_json::from_str(line)?;
        match message {
            ProtocolMessage::ModAction(frame) => Ok(frame),
            other => Err(ControlFrameError::WrongType {
                expected: "mod_action",
                actual: other.kind(),
            }),
        }
    }

    /// The id this line presses, when it is a `mod_action` frame.
    ///
    /// The headless stdin reader tries this before the control-response parse:
    /// a line it cannot recognize is dropped with a debug log, and a button the
    /// host pressed deserves better than silence about whether it arrived.
    #[must_use]
    pub fn id_from_line(line: &str) -> Option<String> {
        Self::parse_line(line).ok().map(|frame| frame.id)
    }
}

/// A `control_response` frame: the host's answer to a
/// [`ControlRequestFrame`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ControlResponseFrame {
    /// The answer envelope.
    pub response: ControlResponseEnvelope,
}

/// The `response` object of a `control_response`.
///
/// `subtype` is `"success"` when [`response`](Self::response) is present and
/// `"error"` when the host could not handle the request; the message then
/// lives in [`error`](Self::error).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ControlResponseEnvelope {
    /// [`CONTROL_SUCCESS_SUBTYPE`] or [`CONTROL_ERROR_SUBTYPE`].
    pub subtype: String,
    /// The request being answered.
    pub request_id: String,
    /// The decision, for a `success` answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<ControlResponseBody>,
    /// The failure detail, for an `error` answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The decision object of a successful control response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ControlResponseBody {
    /// [`CONTROL_BEHAVIOR_ALLOW`], [`CONTROL_BEHAVIOR_ALLOW_SESSION`], or
    /// [`CONTROL_BEHAVIOR_DENY`].
    pub behavior: String,
    /// Human-readable detail; may be empty.
    #[serde(default)]
    pub message: String,
    /// When `true` and the original request permitted it, approve the tool for
    /// the rest of the session rather than just this call.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_session: bool,
    /// The elicitation answers, present only for an elicitation response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<ElicitationAnswers>,
}

/// The answers to an elicitation, carried by a `respond` control response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ElicitationAnswers {
    /// One answer per question, correlated by `header`.
    pub answers: Vec<ElicitationAnswer>,
}

/// One question's answer in an [`ElicitationAnswers`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ElicitationAnswer {
    /// The question header this answers.
    pub header: String,
    /// The selected option labels.
    #[serde(default)]
    pub selected: Vec<String>,
    /// Free-text answer, when the host typed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_text: Option<String>,
}

/// The decision carried by a [`ControlResponseFrame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlDecision {
    /// Run this one call.
    Allow,
    /// Run this call and stop asking for the tool for the rest of the session.
    AllowSession,
    /// Do not run the call.
    Deny,
    /// The host could not answer; the caller decides how to fail closed.
    Error(String),
}

impl ControlResponseFrame {
    /// Build a successful answer.
    #[must_use]
    pub fn success(
        request_id: impl Into<String>,
        behavior: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            response: ControlResponseEnvelope {
                subtype: CONTROL_SUCCESS_SUBTYPE.into(),
                request_id: request_id.into(),
                response: Some(ControlResponseBody {
                    behavior: behavior.into(),
                    message: message.into(),
                    allow_session: false,
                    elicitation: None,
                }),
                error: None,
            },
        }
    }

    /// Approve one call.
    #[must_use]
    pub fn allow(request_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::success(request_id, CONTROL_BEHAVIOR_ALLOW, message)
    }

    /// Deny the call.
    #[must_use]
    pub fn deny(request_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::success(request_id, CONTROL_BEHAVIOR_DENY, message)
    }

    /// Report that the host could not answer.
    #[must_use]
    pub fn error(request_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            response: ControlResponseEnvelope {
                subtype: CONTROL_ERROR_SUBTYPE.into(),
                request_id: request_id.into(),
                response: None,
                error: Some(message.into()),
            },
        }
    }

    /// Mark a successful allow as session-wide.
    #[must_use]
    pub const fn with_allow_session(mut self, allow_session: bool) -> Self {
        if let Some(body) = self.response.response.as_mut() {
            body.allow_session = allow_session;
        }
        self
    }

    /// Answer an elicitation with the host's selections/text.
    #[must_use]
    pub fn elicitation_respond(request_id: impl Into<String>, answers: ElicitationAnswers) -> Self {
        Self {
            response: ControlResponseEnvelope {
                subtype: CONTROL_SUCCESS_SUBTYPE.into(),
                request_id: request_id.into(),
                response: Some(ControlResponseBody {
                    behavior: CONTROL_BEHAVIOR_RESPOND.into(),
                    message: String::new(),
                    allow_session: false,
                    elicitation: Some(answers),
                }),
                error: None,
            },
        }
    }

    /// Cancel an elicitation (the host declines to answer).
    #[must_use]
    pub fn elicitation_cancel(request_id: impl Into<String>) -> Self {
        Self {
            response: ControlResponseEnvelope {
                subtype: CONTROL_SUCCESS_SUBTYPE.into(),
                request_id: request_id.into(),
                response: Some(ControlResponseBody {
                    behavior: CONTROL_BEHAVIOR_CANCEL.into(),
                    message: String::new(),
                    allow_session: false,
                    elicitation: None,
                }),
                error: None,
            },
        }
    }

    /// The elicitation answers, if this is a `respond` elicitation response.
    #[must_use]
    pub fn elicitation_answers(&self) -> Option<&ElicitationAnswers> {
        self.response
            .response
            .as_ref()
            .filter(|body| body.behavior == CONTROL_BEHAVIOR_RESPOND)
            .and_then(|body| body.elicitation.as_ref())
    }

    /// Whether this is an elicitation cancellation.
    #[must_use]
    pub fn is_elicitation_cancel(&self) -> bool {
        self.response
            .response
            .as_ref()
            .is_some_and(|body| body.behavior == CONTROL_BEHAVIOR_CANCEL)
    }

    /// Serialize as exactly one line, including the `type` discriminant.
    #[must_use]
    pub fn to_line(&self) -> String {
        ProtocolMessage::ControlResponse(self.clone()).to_line()
    }

    /// Parse one protocol line and require it to be a `control_response`.
    ///
    /// A `success` answer must carry a `response` object whose behavior is
    /// `allow`, `allow_session`, or `deny`; an `error` answer must name the
    /// request it failed.
    ///
    /// # Errors
    ///
    /// Returns [`ControlFrameError`] for malformed JSON, a different frame
    /// type, an unknown envelope subtype, or a success answer with no usable
    /// decision.
    pub fn parse_line(line: &str) -> Result<Self, ControlFrameError> {
        let message: ProtocolMessage = serde_json::from_str(line)?;
        let frame = match message {
            ProtocolMessage::ControlResponse(frame) => frame,
            other => {
                return Err(ControlFrameError::WrongType {
                    expected: "control_response",
                    actual: other.kind(),
                });
            }
        };
        frame.validate()?;
        Ok(frame)
    }

    /// The decision this frame carries.
    ///
    /// # Errors
    ///
    /// Same validation as [`parse_line`](Self::parse_line).
    pub fn decision(&self) -> Result<ControlDecision, ControlFrameError> {
        self.validate()?;
        match self.response.subtype.as_str() {
            CONTROL_SUCCESS_SUBTYPE => {
                let body = self
                    .response
                    .response
                    .as_ref()
                    .ok_or(ControlFrameError::MissingResponse)?;
                Ok(match body.behavior.as_str() {
                    CONTROL_BEHAVIOR_ALLOW_SESSION => ControlDecision::AllowSession,
                    CONTROL_BEHAVIOR_ALLOW if body.allow_session => ControlDecision::AllowSession,
                    CONTROL_BEHAVIOR_ALLOW => ControlDecision::Allow,
                    CONTROL_BEHAVIOR_DENY => ControlDecision::Deny,
                    other => {
                        return Err(ControlFrameError::UnknownBehavior(other.to_string()));
                    }
                })
            }
            CONTROL_ERROR_SUBTYPE => Ok(ControlDecision::Error(
                self.response
                    .error
                    .clone()
                    .or_else(|| {
                        self.response
                            .response
                            .as_ref()
                            .map(|body| body.message.clone())
                    })
                    .unwrap_or_else(|| "the host could not answer the request".into()),
            )),
            _ => unreachable!("validate rejects unknown subtypes"),
        }
    }

    fn validate(&self) -> Result<(), ControlFrameError> {
        match self.response.subtype.as_str() {
            CONTROL_SUCCESS_SUBTYPE => match self.response.response.as_ref() {
                Some(body)
                    if body.behavior == CONTROL_BEHAVIOR_ALLOW
                        || body.behavior == CONTROL_BEHAVIOR_ALLOW_SESSION
                        || body.behavior == CONTROL_BEHAVIOR_DENY
                        || body.behavior == CONTROL_BEHAVIOR_RESPOND
                        || body.behavior == CONTROL_BEHAVIOR_CANCEL =>
                {
                    Ok(())
                }
                Some(body) => Err(ControlFrameError::UnknownBehavior(body.behavior.clone())),
                None => Err(ControlFrameError::MissingResponse),
            },
            CONTROL_ERROR_SUBTYPE => Ok(()),
            other => Err(ControlFrameError::UnexpectedSubtype(other.to_string())),
        }
    }
}

/// `serde` helper: omit a `false` boolean from the wire form.
// `skip_serializing_if` requires the predicate to take its field by reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Error parsing a control frame.
#[derive(Debug, thiserror::Error)]
pub enum ControlFrameError {
    /// The line was not valid JSON, or did not have the expected shape.
    #[error("malformed control frame: {0}")]
    Json(#[from] serde_json::Error),
    /// The line carried a different protocol frame type.
    #[error("expected a {expected} frame, got {actual}")]
    WrongType {
        /// The frame kind the caller required.
        expected: &'static str,
        /// The frame kind that was actually present.
        actual: &'static str,
    },
    /// The request/response subtype is not one this crate understands.
    #[error("unexpected control subtype: {0}")]
    UnexpectedSubtype(String),
    /// A successful response carried no decision object.
    #[error("control response is missing its response body")]
    MissingResponse,
    /// The decision object named a behavior other than allow or deny.
    #[error("unknown control response behavior: {0}")]
    UnknownBehavior(String),
}

// ── Content-block constructors ──────────────────────────────────────────

/// A `text` content block.
#[must_use]
pub fn text_block(text: impl Into<String>) -> Value {
    serde_json::json!({ "type": "text", "text": text.into() })
}

/// A `tool_use` content block.
#[must_use]
pub fn tool_use_block(
    id: impl Into<String>,
    name: impl Into<String>,
    input: impl Into<Value>,
) -> Value {
    serde_json::json!({
        "type": "tool_use",
        "id": id.into(),
        "name": name.into(),
        "input": input.into(),
    })
}

/// A `tool_result` content block.
#[must_use]
pub fn tool_result_block(tool_use_id: impl Into<String>, content: impl Into<String>) -> Value {
    serde_json::json!({
        "type": "tool_result",
        "tool_use_id": tool_use_id.into(),
        "content": content.into(),
    })
}

/// A `tool_result` block that carries images beside its text.
///
/// `images` is `(media_type, base64 data)` per image. With no images this is
/// exactly [`tool_result_block`]; with images the `content` becomes the same
/// text-plus-image array the provider receives, so a stream-json consumer can
/// render what the model saw.
#[must_use]
pub fn tool_result_block_with_images(
    tool_use_id: impl Into<String>,
    content: impl Into<String>,
    images: &[(String, String)],
) -> Value {
    let tool_use_id = tool_use_id.into();
    let content = content.into();
    if images.is_empty() {
        return tool_result_block(tool_use_id, content);
    }
    let mut blocks = Vec::with_capacity(images.len() + 1);
    if !content.is_empty() {
        blocks.push(serde_json::json!({ "type": "text", "text": content }));
    }
    for (media_type, data) in images {
        blocks.push(serde_json::json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": data,
            },
        }));
    }
    serde_json::json!({
        "type": "tool_result",
        "tool_use_id": tool_use_id,
        "content": blocks,
    })
}

// ── Sink ────────────────────────────────────────────────────────────────

/// Writes protocol frames to an output stream, one line per frame.
///
/// This is a sink, not a bus: it holds exactly one writer and no subscription
/// registry. The CLI hands it `stdout`; conceptually it is "one producer → one
/// serialized output".
#[derive(Debug)]
pub struct MessageSink<W: Write> {
    writer: W,
    handshake: Option<Handshake>,
    handshake_emitted: bool,
}

/// A [`MessageSink`] writing to standard output — the CLI's ordinary case.
pub type StdoutSink = MessageSink<io::Stdout>;

impl<W: Write> MessageSink<W> {
    /// Wrap a writer.
    pub const fn new(writer: W) -> Self {
        Self {
            writer,
            handshake: None,
            handshake_emitted: false,
        }
    }

    /// Attach a handshake: the sink writes the `init` frame before the first
    /// content frame it is asked for, and never again.
    ///
    /// Attaching is a builder method rather than a `new` parameter because
    /// not every sink is a protocol stream — the permission journal and the
    /// event store wrap writers that must not grow an `init` line.
    #[must_use]
    pub fn with_handshake(mut self, handshake: Handshake) -> Self {
        self.handshake = Some(handshake);
        self
    }

    /// Write one frame as one line and flush.
    ///
    /// Flushing per frame is deliberate: a host reading this stream must see a
    /// frame as soon as the producer emits it, not when an internal buffer
    /// fills.
    ///
    /// A `result` frame is refused here: it is the turn's one and only closing
    /// signal, and [`Turn::emit_turn_complete`] is the only path that writes
    /// it. Without the refusal a caller could put two results in one turn by
    /// bypassing the guard.
    pub fn emit(&mut self, message: &ProtocolMessage) -> io::Result<()> {
        if message.is_result() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "result frames must go through Turn::emit_turn_complete",
            ));
        }
        self.write(message)
    }

    /// Write a frame without the public guard — and, for a sink with a
    /// handshake pending, the `init` frame before it. This is the single
    /// funnel every frame path goes through, so the handshake cannot be
    /// skipped by emitting out of order.
    fn write(&mut self, message: &ProtocolMessage) -> io::Result<()> {
        if let Some(handshake) = self.handshake.as_ref()
            && !self.handshake_emitted
        {
            self.handshake_emitted = true;
            let init = ProtocolMessage::System(SystemFrame::init(handshake));
            self.writer.write_all(init.to_line().as_bytes())?;
        }
        self.writer.write_all(message.to_line().as_bytes())?;
        self.writer.flush()
    }

    /// Align the pending handshake with the session the run settled on.
    ///
    /// The sink can be built before the engine exists; the first frame it
    /// writes is the handshake, so a session id assigned after construction
    /// must be able to reach it. Once the handshake has been written this is
    /// a no-op — the frame the host already read cannot change.
    pub fn note_session(&mut self, session_id: &str) {
        if let Some(handshake) = self.handshake.as_mut()
            && !self.handshake_emitted
        {
            handshake.session_id = session_id.to_string();
        }
    }

    /// Begin a turn.
    ///
    /// The returned [`Turn`] is the only sanctioned way to emit the turn's
    /// `result`, and it consumes itself when doing so — so a turn cannot
    /// produce two. Dropping it without a result writes an error result rather
    /// than leaving the turn with none.
    pub fn begin_turn(&mut self, session_id: impl Into<String>) -> Turn<'_, W> {
        Turn {
            sink: self,
            session_id: session_id.into(),
            started: std::time::Instant::now(),
            completed: false,
        }
    }

    /// Borrow the underlying writer.
    pub const fn get_ref(&self) -> &W {
        &self.writer
    }

    /// Unwrap the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }
}

/// A turn in progress.
///
/// Dropping a `Turn` without completing it writes an error `result` rather
/// than leaving the turn open: the reference always emits a `result`, even for
/// a failed turn.
#[derive(Debug)]
pub struct Turn<'a, W: Write> {
    sink: &'a mut MessageSink<W>,
    session_id: String,
    started: std::time::Instant,
    completed: bool,
}

impl<W: Write> Turn<'_, W> {
    /// Emit a non-`result` frame for this turn.
    ///
    /// A `result` frame is refused here — use
    /// [`emit_turn_complete`](Self::emit_turn_complete), which is what makes
    /// "exactly one result" hold.
    pub fn emit(&mut self, message: &ProtocolMessage) -> Result<(), TurnError> {
        if message.is_result() {
            return Err(TurnError::ResultMustUseEmitTurnComplete);
        }
        self.sink.emit(message).map_err(TurnError::Io)
    }

    /// Finish the turn, writing its single `result` frame.
    ///
    /// Consumes the turn, so it cannot be called twice.
    pub fn emit_turn_complete(mut self, result: ResultFrame) -> Result<(), TurnError> {
        self.sink
            .write(&ProtocolMessage::Result(result))
            .map_err(TurnError::Io)?;
        self.completed = true;
        Ok(())
    }

    /// Whether the turn's `result` has been written.
    #[must_use]
    pub const fn is_completed(&self) -> bool {
        self.completed
    }
}

impl<W: Write> Drop for Turn<'_, W> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }

        let frame = ResultFrame::error(
            self.session_id.clone(),
            result_subtype::ERROR_DURING_EXECUTION,
            u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            1,
        );
        if self.sink.write(&ProtocolMessage::Result(frame)).is_err() {
            tracing::warn!(
                "turn ended without a result and the fallback result could not be written"
            );
        }
    }
}

/// Error from emitting a turn.
#[derive(Debug, thiserror::Error)]
pub enum TurnError {
    /// The output stream failed.
    #[error("protocol sink I/O error: {0}")]
    Io(#[from] io::Error),
    /// A `result` frame was passed to [`Turn::emit`].
    #[error("result frames must be emitted with Turn::emit_turn_complete")]
    ResultMustUseEmitTurnComplete,
}

/// The JSON Schema of every frame [`ProtocolMessage`] can carry.
///
/// This is the protocol's machine-readable contract: the committed
/// `schemas/protocol-v1.json` is generated from here, and CI fails when the
/// two drift. Regenerate with
/// `cargo run -p codape-events --bin codape-events-schema > schemas/protocol-v1.json`.
///
/// The result is normalized to sorted object keys: `serde_json`'s map is
/// insertion-ordered when any crate in the build graph enables its
/// `preserve_order` feature, and a workspace build sees that while a
/// single-crate build does not. Without the normalization the same code
/// would print two different byte streams depending on which packages
/// `cargo` happened to unify features across — a false schema drift on
/// CI. Object order carries no meaning in JSON Schema, so sorting is
/// lossless.
#[must_use]
pub fn protocol_schema() -> Value {
    let schema = schemars::schema_for!(ProtocolMessage);
    normalize_schema(serde_json::to_value(&schema).expect("a schema is serializable"))
}

/// The `format` vocabularies a conforming validator knows, and nothing else.
///
/// `schemars` copies a Rust type name into `format` for integer wrappers —
/// `u64` becomes `"uint64"`, `NonZeroU32` becomes `"uint32"` — and none of those
/// strings exist in JSON Schema. A validator with strict schemas (ajv's default)
/// refuses the document outright over them; a lenient one ignores them and says so
/// once per frame. Either way the field carries no constraint the sibling `type`
/// does not already carry, so what survives normalization is what a consumer can
/// actually check.
const STANDARD_FORMATS: &[&str] = &[
    "date-time",
    "date",
    "time",
    "duration",
    "email",
    "idn-email",
    "hostname",
    "idn-hostname",
    "ipv4",
    "ipv6",
    "uri",
    "uri-reference",
    "iri",
    "iri-reference",
    "uuid",
    "uri-template",
    "json-pointer",
    "relative-json-pointer",
    "regex",
];

/// Every `format` string in `schema` that no validator will recognise.
///
/// Exported so each committed schema has a test that keeps this list empty rather
/// than a comment asking people to be careful.
#[must_use]
pub fn unknown_formats(schema: &Value) -> Vec<String> {
    let mut found = Vec::new();
    collect_unknown_formats(schema, &mut found);
    found.sort();
    found.dedup();
    found
}

fn collect_unknown_formats(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(format)) = map.get("format")
                && !STANDARD_FORMATS.contains(&format.as_str())
            {
                found.push(format.clone());
            }
            for child in map.values() {
                collect_unknown_formats(child, found);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_unknown_formats(child, found);
            }
        }
        _ => {}
    }
}

fn strip_unknown_formats(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(key, child)| {
                    !(key == "format"
                        && matches!(child, Value::String(text) if !STANDARD_FORMATS.contains(&text.as_str())))
                })
                .map(|(key, child)| (key, strip_unknown_formats(child)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(strip_unknown_formats).collect()),
        other => other,
    }
}

/// Rebuild every JSON object with its keys in sorted order, recursively, after
/// dropping `format` values no validator knows.
///
/// Every committed schema in this workspace is run through this, for the
/// `preserve_order` reason spelled out on [`protocol_schema`]; object order
/// carries no meaning in JSON Schema, so it is lossless.
#[must_use]
pub fn normalize_schema(value: Value) -> Value {
    sort_keys(strip_unknown_formats(value))
}

fn sort_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: std::collections::BTreeMap<String, Value> = map
                .into_iter()
                .map(|(key, value)| (key, sort_keys(value)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sort_keys).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::BufWriter;
    use std::rc::Rc;

    #[test]
    fn a_tool_result_carries_images_only_when_present() {
        let plain = tool_result_block_with_images("t1", "text", &[]);
        assert_eq!(plain["content"], "text");

        let with_image = tool_result_block_with_images(
            "t1",
            "text",
            &[("image/png".to_string(), "AAAA".to_string())],
        );
        let blocks = with_image["content"].as_array().expect("content array");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["source"]["media_type"], "image/png");
        assert_eq!(blocks[1]["source"]["data"], "AAAA");
    }

    fn assistant_line(session: &str, text: &str) -> ProtocolMessage {
        ProtocolMessage::Assistant(AssistantFrame {
            message: MessageBody::assistant(vec![text_block(text)]),
            parent_tool_use_id: None,
            session_id: session.into(),
        })
    }

    #[test]
    fn to_line_is_exactly_one_line_even_when_text_has_newlines() {
        let frame = assistant_line("s1", "first\nsecond\r\nthird");
        let line = frame.to_line();

        assert!(line.ends_with('\n'), "frame must be newline-terminated");
        assert_eq!(
            line.matches('\n').count(),
            1,
            "the only newline is the record separator: {line:?}"
        );
        assert!(!line.contains('\r'), "carriage returns must be escaped too");

        // The newline survives as data, escaped inside the JSON string.
        let parsed: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(
            parsed["message"]["content"][0]["text"],
            "first\nsecond\r\nthird"
        );
    }

    #[test]
    fn discriminants_are_spelled_as_the_reference_spells_them() {
        let frames = vec![
            (assistant_line("s1", "hi"), "assistant", None::<&str>),
            (
                ProtocolMessage::User(UserFrame {
                    message: MessageBody::user(vec![tool_result_block("t1", "ok")]),
                    parent_tool_use_id: None,
                    session_id: "s1".into(),
                }),
                "user",
                None,
            ),
            (
                ProtocolMessage::System(SystemFrame {
                    subtype: "init".into(),
                    session_id: "s1".into(),
                    data: Map::new(),
                }),
                "system",
                Some("init"),
            ),
            (
                ProtocolMessage::Result(ResultFrame::success("s1", "done", 12, 3)),
                "result",
                Some(result_subtype::SUCCESS),
            ),
            (
                ProtocolMessage::StreamEvent(StreamEventFrame {
                    event: serde_json::json!({"type": "content_block_delta"}),
                    parent_tool_use_id: None,
                    session_id: "s1".into(),
                }),
                "stream_event",
                None,
            ),
        ];

        for (frame, expected_type, expected_subtype) in frames {
            let value: Value = serde_json::from_str(frame.to_line().trim_end()).unwrap();
            assert_eq!(value["type"], expected_type, "frame: {frame:?}");
            assert_eq!(frame.kind(), expected_type);
            match expected_subtype {
                Some(sub) => assert_eq!(value["subtype"], sub, "frame: {frame:?}"),
                None => assert!(value.get("subtype").is_none(), "frame: {frame:?}"),
            }
            assert_eq!(frame.subtype(), expected_subtype);
        }
    }

    #[test]
    fn system_subtype_sits_beside_type_at_the_top_level() {
        let frame = ProtocolMessage::System(SystemFrame {
            subtype: "compact_boundary".into(),
            session_id: "s1".into(),
            data: Map::new(),
        });
        let value: Value = serde_json::from_str(frame.to_line().trim_end()).unwrap();
        assert_eq!(value["type"], "system");
        assert_eq!(value["subtype"], "compact_boundary");
    }

    #[test]
    fn frames_roundtrip_through_json() {
        let frames = vec![
            assistant_line("s1", "hello\nworld"),
            ProtocolMessage::User(UserFrame {
                message: MessageBody::user(vec![tool_result_block("t1", "ok")])
                    .with_extra("uuid", serde_json::json!("u-1")),
                parent_tool_use_id: Some("t0".into()),
                session_id: "s1".into(),
            }),
            ProtocolMessage::System(SystemFrame {
                subtype: "init".into(),
                session_id: "s1".into(),
                data: serde_json::json!({"cwd": "/tmp"})
                    .as_object()
                    .unwrap()
                    .clone(),
            }),
            ProtocolMessage::Result(ResultFrame::error(
                "s1",
                result_subtype::ERROR_DURING_EXECUTION,
                5,
                1,
            )),
            ProtocolMessage::StreamEvent(StreamEventFrame {
                event: serde_json::json!({"type": "message_start"}),
                parent_tool_use_id: None,
                session_id: "s1".into(),
            }),
        ];

        for frame in frames {
            let decoded: ProtocolMessage =
                serde_json::from_str(frame.to_line().trim_end()).unwrap();
            assert_eq!(decoded, frame, "round-trip must preserve the frame");
        }
    }

    #[test]
    fn unmodelled_system_fields_are_preserved() {
        let frame = ProtocolMessage::System(SystemFrame {
            subtype: "init".into(),
            session_id: "s1".into(),
            data: serde_json::json!({"cwd": "/tmp", "model": "m"})
                .as_object()
                .unwrap()
                .clone(),
        });
        let value: Value = serde_json::from_str(frame.to_line().trim_end()).unwrap();
        assert_eq!(value["cwd"], "/tmp");
        assert_eq!(value["model"], "m");
    }

    #[test]
    fn a_turn_emits_exactly_one_result() {
        let mut sink = MessageSink::new(Vec::new());
        {
            let mut turn = sink.begin_turn("s1");
            turn.emit(&assistant_line("s1", "hi")).unwrap();
            // A result may not sneak in through the ordinary emit path.
            let stray = ProtocolMessage::Result(ResultFrame::success("s1", "nope", 0, 1));
            assert!(matches!(
                turn.emit(&stray),
                Err(TurnError::ResultMustUseEmitTurnComplete)
            ));
            turn.emit_turn_complete(ResultFrame::success("s1", "done", 1, 1))
                .unwrap();
        }

        let out = String::from_utf8(sink.into_inner()).unwrap();
        let results = out
            .lines()
            .filter(|line| serde_json::from_str::<Value>(line).unwrap()["type"] == "result")
            .count();
        assert_eq!(results, 1, "a turn must end with exactly one result frame");
    }

    /// The sink itself refuses a result, so a caller cannot bypass the turn
    /// guard by writing a second one directly.
    #[test]
    fn the_sink_refuses_a_result_that_did_not_come_from_a_turn() {
        let mut sink = MessageSink::new(Vec::new());
        let stray = ProtocolMessage::Result(ResultFrame::success("s1", "nope", 0, 1));
        let error = sink.emit(&stray).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// A turn dropped without its result still closes the stream with an error
    /// result; zero results would leave a host waiting forever.
    #[test]
    fn dropping_a_turn_writes_an_error_result() {
        let mut sink = MessageSink::new(Vec::new());
        {
            let mut turn = sink.begin_turn("s1");
            turn.emit(&assistant_line("s1", "partial")).unwrap();
            // Dropped without emit_turn_complete.
        }

        let out = String::from_utf8(sink.into_inner()).unwrap();
        let results: Vec<Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|value: &Value| value["type"] == "result")
            .collect();
        assert_eq!(results.len(), 1, "a dropped turn must still close itself");
        assert_eq!(results[0]["subtype"], "error_during_execution");
        assert_eq!(results[0]["is_error"], true);
        assert_eq!(results[0]["session_id"], "s1");
    }

    #[test]
    fn sink_writes_in_order() {
        let mut sink = MessageSink::new(Vec::new());
        sink.emit(&assistant_line("s1", "one")).unwrap();
        sink.emit(&ProtocolMessage::System(SystemFrame {
            subtype: "status".into(),
            session_id: "s1".into(),
            data: Map::new(),
        }))
        .unwrap();

        let out = String::from_utf8(sink.into_inner()).unwrap();
        let kinds: Vec<String> = out
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(kinds, vec!["assistant", "system"]);
    }

    #[test]
    fn the_schema_describes_every_frame_discriminant() {
        let schema = protocol_schema();
        let text = schema.to_string();
        for discriminant in [
            "assistant",
            "user",
            "system",
            "result",
            "stream_event",
            "control_request",
            "control_response",
        ] {
            assert!(
                text.contains(&format!("\"{discriminant}\"")),
                "the schema must name the {discriminant} variant"
            );
        }
        let defs = schema["$defs"].as_object().expect("the schema has defs");
        for frame in [
            "AssistantFrame",
            "UserFrame",
            "SystemFrame",
            "ResultFrame",
            "StreamEventFrame",
            "ControlRequestFrame",
            "ControlResponseFrame",
            "ModActionFrame",
        ] {
            assert!(defs.contains_key(frame), "missing {frame} in the schema");
        }
    }

    /// The committed schema is the contract hosts parse; this is the same
    /// guard `scripts/check-protocol-schema.py` runs in CI, at the byte level.
    #[test]
    fn the_committed_schema_matches_the_code() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/events has a parent")
            .parent()
            .expect("workspace root")
            .join("schemas")
            .join("protocol-v1.json");
        let committed = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} is not readable: {error}", path.display()));
        let generated = serde_json::to_string_pretty(&protocol_schema()).unwrap() + "\n";
        assert_eq!(
            committed, generated,
            "the committed schema drifted; regenerate it with \
             cargo run -p codape-events --bin codape-events-schema > schemas/protocol-v1.json"
        );
    }

    /// A `format` string outside JSON Schema's vocabulary makes the document
    /// unusable by a validator running strict schemas — which is ajv's default — and
    /// it constrains nothing the sibling `type` does not already constrain. So it is
    /// dropped, and the committed schema is what a host parses.
    #[test]
    fn an_invented_format_does_not_survive_normalization() {
        let schema = serde_json::json!({
            "properties": {"duration_ms": {"format": "uint64", "type": "integer"}},
            "type": "object",
        });
        assert_eq!(
            normalize_schema(schema)["properties"]["duration_ms"],
            serde_json::json!({"type": "integer"}),
            "the type survives, the Rust type name does not",
        );
    }

    /// Dropping the invented ones must not mean dropping the real ones: a host
    /// generating a date parser depends on `date-time` being present.
    #[test]
    fn a_standard_format_survives_normalization() {
        let schema = serde_json::json!({"format": "date-time", "type": "string"});
        assert_eq!(normalize_schema(schema)["format"], "date-time");
    }

    #[test]
    fn the_emitted_protocol_schema_holds_no_invented_formats() {
        assert_eq!(
            unknown_formats(&protocol_schema()),
            Vec::<String>::new(),
            "every format a host's validator will reject has to be gone before commit",
        );
    }

    /// The vocabulary is only as good as the check that reads it, so the detector
    /// is tested against a document that does contain a stray format.
    #[test]
    fn the_format_detector_finds_an_invented_format() {
        let schema = serde_json::json!({
            "properties": {"age_secs": {"format": "int64", "type": "integer"}},
        });
        assert_eq!(unknown_formats(&schema), vec!["int64".to_string()]);
    }

    /// A button press is the one frame the host writes that is not an answer to
    /// a request, so its shape is pinned here: `type` and `id`, nothing else.
    #[test]
    fn a_mod_action_frame_is_one_line_and_carries_only_its_id() {
        let frame = ProtocolMessage::ModAction(ModActionFrame {
            id: "show-details".to_string(),
        });
        let line = frame.to_line();
        assert_eq!(line, "{\"type\":\"mod_action\",\"id\":\"show-details\"}\n");
        assert_eq!(frame.kind(), "mod_action");
        assert_eq!(
            ModActionFrame::parse_line(line.trim_end())
                .expect("parses back")
                .id,
            "show-details"
        );
    }

    /// A host that writes the wrong frame gets a typed refusal, not a silent
    /// drop: an approval answered as a button press must not look like nothing
    /// arrived.
    #[test]
    fn a_mod_action_line_rejects_other_frame_types() {
        let control = serde_json::to_string(&ProtocolMessage::ControlResponse(
            ControlResponseFrame::allow("r1", ""),
        ))
        .expect("a control response serializes");
        let error = ModActionFrame::parse_line(&control).unwrap_err();
        assert!(
            matches!(
                error,
                ControlFrameError::WrongType {
                    expected: "mod_action",
                    actual: "control_response"
                }
            ),
            "{error:?}"
        );
        assert!(ModActionFrame::parse_line("{ not json").is_err());
        // No id is not a press.
        assert!(ModActionFrame::parse_line(r#"{"type":"mod_action"}"#).is_err());
    }

    #[test]
    fn an_elicitation_request_roundtrips_with_its_questions() {
        let frame = ControlRequestFrame::elicitation(
            "elic_1",
            vec![ElicitationQuestion {
                question: "Which database?".into(),
                header: "db".into(),
                options: vec![
                    ElicitationOption {
                        label: "Postgres".into(),
                        description: "relational".into(),
                    },
                    ElicitationOption {
                        label: "SQLite".into(),
                        description: String::new(),
                    },
                ],
                multi_select: false,
            }],
        );
        let line = frame.to_line();
        let value: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(value["type"], "control_request");
        assert_eq!(value["request"]["subtype"], "elicitation");
        assert_eq!(value["request"]["questions"][0]["header"], "db");
        let decoded = ControlRequestFrame::parse_line(line.trim_end()).unwrap();
        assert_eq!(decoded, frame);
        assert!(decoded.as_elicitation().is_some());
        assert!(decoded.as_can_use_tool().is_none());
    }

    #[test]
    fn an_elicitation_response_roundtrips_with_its_answers() {
        let frame = ControlResponseFrame::elicitation_respond(
            "elic_1",
            ElicitationAnswers {
                answers: vec![ElicitationAnswer {
                    header: "db".into(),
                    selected: vec!["Postgres".into()],
                    other_text: None,
                }],
            },
        );
        let line = frame.to_line();
        let decoded = ControlResponseFrame::parse_line(line.trim_end()).unwrap();
        assert_eq!(decoded, frame);
        let answers = decoded
            .elicitation_answers()
            .expect("respond carries answers");
        assert_eq!(answers.answers[0].selected, vec!["Postgres".to_string()]);
        assert!(!decoded.is_elicitation_cancel());

        let cancel = ControlResponseFrame::elicitation_cancel("elic_1");
        let cancel_line = cancel.to_line();
        let decoded_cancel = ControlResponseFrame::parse_line(cancel_line.trim_end()).unwrap();
        assert!(decoded_cancel.is_elicitation_cancel());
        assert!(decoded_cancel.elicitation_answers().is_none());
    }

    /// The v1 additive guarantee: a `can_use_tool` request and response serialize
    /// exactly as they did before elicitation existed.
    #[test]
    fn can_use_tool_frames_are_byte_stable() {
        let request = ControlRequestFrame::can_use_tool(
            "perm_1",
            "bash",
            serde_json::json!({"command": "ls"}),
            "list files",
            true,
        );
        let request_json: Value = serde_json::from_str(request.to_line().trim_end()).unwrap();
        assert_eq!(request_json["request"]["subtype"], "can_use_tool");
        assert_eq!(request_json["request"]["tool_name"], "bash");
        assert!(request_json["request"].get("elicitation").is_none());
        assert!(request_json["request"].get("questions").is_none());

        let response = ControlResponseFrame::allow("perm_1", "ok");
        let response_json: Value = serde_json::from_str(response.to_line().trim_end()).unwrap();
        assert_eq!(response_json["response"]["response"]["behavior"], "allow");
        assert!(
            response_json["response"]["response"]
                .get("elicitation")
                .is_none()
        );

        // The permission reader still rejects an elicitation request.
        let elic = ControlRequestFrame::elicitation("elic_1", vec![]).to_line();
        assert!(ControlRequestFrame::parse_can_use_tool_line(elic.trim_end()).is_err());
    }

    #[test]
    fn the_handshake_init_precedes_every_content_frame() {
        let handshake = Handshake {
            session_id: "s1".into(),
            model: Some("test-model".into()),
            capabilities: serde_json::json!({
                capability::STREAM_EVENTS: true,
                capability::CAN_USE_TOOL: true,
            })
            .as_object()
            .unwrap()
            .clone(),

            permission_mode: None,
        };
        let mut sink = MessageSink::new(Vec::new()).with_handshake(handshake);
        sink.emit(&assistant_line("s1", "one")).unwrap();
        sink.emit(&assistant_line("s1", "two")).unwrap();

        let out = String::from_utf8(sink.into_inner()).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "init, then the two content frames");

        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["type"], "system");
        assert_eq!(first["subtype"], "init");
        assert_eq!(first["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(first["session_id"], "s1");
        assert_eq!(first["model"], "test-model");
        assert_eq!(first["capabilities"][capability::STREAM_EVENTS], true);
        assert_eq!(first["capabilities"][capability::CAN_USE_TOOL], true);

        let second: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["type"], "assistant");
        for line in &lines[1..] {
            let value: Value = serde_json::from_str(line).unwrap();
            assert_ne!(value["subtype"], "init", "the handshake is written once");
        }
    }

    #[test]
    fn the_handshake_also_opens_a_stream_whose_first_write_is_a_turn_result() {
        let handshake = Handshake {
            session_id: String::new(),
            model: None,
            capabilities: Map::new(),
            permission_mode: None,
        };
        let mut sink = MessageSink::new(Vec::new()).with_handshake(handshake);
        let turn = sink.begin_turn(String::new());
        drop(turn);

        let out = String::from_utf8(sink.into_inner()).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "init, then the result the dropped turn writes"
        );
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["subtype"], "init");
        assert!(
            first.get("model").is_none(),
            "an unknown model is absent, not empty"
        );
        assert_eq!(first["capabilities"], Value::Object(Map::new()));
        // A handshake that was not given a mode says nothing about one, in the same
        // way it omits an unknown model: absent, not invented.
        assert!(
            first.get("permission_mode").is_none(),
            "an unset mode is absent, not empty: {first}"
        );
    }

    #[test]
    fn note_session_moves_only_a_pending_handshake() {
        let handshake = Handshake {
            session_id: String::new(),
            model: None,
            capabilities: Map::new(),
            permission_mode: None,
        };
        let mut sink = MessageSink::new(Vec::new()).with_handshake(handshake);
        sink.note_session("late-id");
        sink.emit(&assistant_line("late-id", "one")).unwrap();
        let out = String::from_utf8(sink.into_inner()).unwrap();
        let first: Value = serde_json::from_str(out.lines().next().unwrap()).unwrap();
        assert_eq!(
            first["session_id"], "late-id",
            "a pending handshake is moved"
        );

        // Once the handshake line is out, the frame the host read is history.
        let mut after = MessageSink::new(Vec::new()).with_handshake(Handshake {
            session_id: "a".into(),
            model: None,
            capabilities: Map::new(),

            permission_mode: None,
        });
        after.emit(&assistant_line("a", "one")).unwrap();
        after.note_session("too-late");
        after.emit(&assistant_line("a", "two")).unwrap();
        let out = String::from_utf8(after.into_inner()).unwrap();
        let first: Value = serde_json::from_str(out.lines().next().unwrap()).unwrap();
        assert_eq!(
            first["session_id"], "a",
            "an emitted handshake does not move"
        );
    }

    #[test]
    fn a_sink_without_a_handshake_writes_no_init() {
        let mut sink = MessageSink::new(Vec::new());
        sink.emit(&assistant_line("s1", "only")).unwrap();
        let out = String::from_utf8(sink.into_inner()).unwrap();
        assert_eq!(out.lines().count(), 1);
        assert!(!out.contains("\"init\""));
    }

    #[test]
    fn the_init_frame_roundtrips_as_a_system_frame() {
        let handshake = Handshake {
            session_id: "s9".into(),
            model: Some("m".into()),
            capabilities: Map::new(),
            permission_mode: Some("plan".into()),
        };
        let frame = ProtocolMessage::System(SystemFrame::init(&handshake));
        let decoded: ProtocolMessage = serde_json::from_str(frame.to_line().trim_end()).unwrap();
        assert_eq!(decoded, frame);
        // The mode survives the trip through the wire and back, since a host reads
        // it off the frame rather than off the Rust type.
        let value: serde_json::Value =
            serde_json::from_str(frame.to_line().trim_end()).expect("init is JSON");
        assert_eq!(value["permission_mode"], "plan");
    }

    /// A writer whose buffer a test can inspect, to observe when data arrives.
    struct SharedWriter(Rc<RefCell<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn sink_flushes_each_frame() {
        // A BufWriter that is only flushed by the sink: if `emit` stopped
        // flushing, nothing would reach the shared buffer before the drop.
        let shared: Rc<RefCell<Vec<u8>>> = Rc::new(RefCell::new(Vec::new()));

        let mut sink = MessageSink::new(BufWriter::new(SharedWriter(Rc::clone(&shared))));
        sink.emit(&assistant_line("s1", "hello")).unwrap();

        assert!(
            !shared.borrow().is_empty(),
            "emit must flush, or a slow reader never sees the frame"
        );
    }

    #[test]
    fn control_request_roundtrips_with_the_documented_shape() {
        let frame = ControlRequestFrame::can_use_tool(
            "req-1",
            "Bash",
            serde_json::json!({"command": "rm -rf /tmp/x"}),
            "Bash needs approval",
            true,
        );
        let line = frame.to_line();
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1, "one frame, one line");

        let value: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(value["type"], "control_request");
        assert_eq!(value["request_id"], "req-1");
        assert_eq!(value["request"]["subtype"], "can_use_tool");
        assert_eq!(value["request"]["tool_name"], "Bash");
        assert_eq!(value["request"]["input"]["command"], "rm -rf /tmp/x");
        assert_eq!(value["request"]["reason"], "Bash needs approval");
        assert_eq!(value["request"]["allow_session"], true);

        assert_eq!(
            ControlRequestFrame::parse_line(line.trim_end()).unwrap(),
            frame
        );
    }

    #[test]
    fn control_response_roundtrips_for_success_and_error() {
        for frame in [
            ControlResponseFrame::allow("req-1", "ok"),
            ControlResponseFrame::deny("req-2", "no"),
            ControlResponseFrame::allow("req-3", "always").with_allow_session(true),
            ControlResponseFrame::error("req-4", "unsupported tool"),
        ] {
            let line = frame.to_line();
            assert!(line.ends_with('\n'));
            assert_eq!(line.matches('\n').count(), 1, "one frame, one line");
            let value: Value = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(value["type"], "control_response");
            assert_eq!(
                ControlResponseFrame::parse_line(line.trim_end()).unwrap(),
                frame
            );
        }
    }

    #[test]
    fn control_response_decisions_match_the_behavior() {
        assert_eq!(
            ControlResponseFrame::allow("r", "").decision().unwrap(),
            ControlDecision::Allow
        );
        assert_eq!(
            ControlResponseFrame::deny("r", "").decision().unwrap(),
            ControlDecision::Deny
        );
        assert_eq!(
            ControlResponseFrame::allow("r", "")
                .with_allow_session(true)
                .decision()
                .unwrap(),
            ControlDecision::AllowSession
        );
        // A host may also spell the session-wide answer as its own behavior.
        let line = r#"{"type":"control_response","response":{"subtype":"success","request_id":"r","response":{"behavior":"allow_session"}}}"#;
        assert_eq!(
            ControlResponseFrame::parse_line(line)
                .unwrap()
                .decision()
                .unwrap(),
            ControlDecision::AllowSession
        );
        assert!(matches!(
            ControlResponseFrame::error("r", "boom").decision().unwrap(),
            ControlDecision::Error(message) if message == "boom"
        ));
    }

    #[test]
    fn malformed_control_frames_are_rejected() {
        // Not JSON at all.
        assert!(ControlRequestFrame::parse_line("not json").is_err());
        assert!(ControlResponseFrame::parse_line("not json").is_err());

        // A different frame kind.
        assert!(matches!(
            ControlRequestFrame::parse_line(&assistant_line("s1", "hi").to_line()),
            Err(ControlFrameError::WrongType {
                expected: "control_request",
                ..
            })
        ));

        // Missing required field.
        assert!(
            ControlRequestFrame::parse_line(r#"{"type":"control_request","request_id":"r"}"#)
                .is_err()
        );

        // Unknown request subtype: the tagged enum has no such variant, so the
        // line fails deserialization (still rejected, now at the serde layer).
        assert!(matches!(
            ControlRequestFrame::parse_line(
                r#"{"type":"control_request","request_id":"r","request":{"subtype":"other","tool_name":"Bash","input":{}}}"#
            ),
            Err(ControlFrameError::Json(_))
        ));

        // A success response with no decision.
        assert!(matches!(
            ControlResponseFrame::parse_line(
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"r"}}"#
            ),
            Err(ControlFrameError::MissingResponse)
        ));

        // A success response with an unknown behavior.
        assert!(matches!(
            ControlResponseFrame::parse_line(
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"r","response":{"behavior":"maybe","message":""}}}"#
            ),
            Err(ControlFrameError::UnknownBehavior(_))
        ));

        // An unknown envelope subtype.
        assert!(matches!(
            ControlResponseFrame::parse_line(
                r#"{"type":"control_response","response":{"subtype":"weird","request_id":"r"}}"#
            ),
            Err(ControlFrameError::UnexpectedSubtype(_))
        ));
    }

    /// The control frames are real protocol frames: the same one-line and
    /// discriminant guarantees apply to them.
    #[test]
    fn control_frames_report_their_kind_and_stay_on_one_line() {
        let request = ProtocolMessage::ControlRequest(ControlRequestFrame::can_use_tool(
            "r",
            "Bash",
            serde_json::json!({"command": "a\nb"}),
            "reason\nwith newline",
            false,
        ));
        let response = ProtocolMessage::ControlResponse(ControlResponseFrame::deny("r", "no"));

        assert_eq!(request.kind(), "control_request");
        assert_eq!(response.kind(), "control_response");
        for frame in [request, response] {
            assert_eq!(frame.to_line().matches('\n').count(), 1);
            let decoded: ProtocolMessage =
                serde_json::from_str(frame.to_line().trim_end()).unwrap();
            assert_eq!(decoded, frame);
        }
    }
}
