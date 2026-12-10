"""Types for codape-server (daemon WebSocket).

Generated from the committed schema by `scripts/gen-sdk-types.py` — edit the
schema, not this file.

A key is `NotRequired` exactly when the schema does not require it: both
protocols add fields without a version bump, so a reader must not demand one.
Unknown keys survive at runtime, and `dict[str, object]` marks a payload the
schema deliberately passes through unmodelled.
"""

from __future__ import annotations

from typing import Literal, NotRequired, TypedDict

class ElicitationOption(TypedDict):
    """An elicitation option presented to the user"""
    description: str
    label: str

class ElicitationQuestion(TypedDict):
    """A single elicitation question"""
    header: str
    multi_select: bool
    options: list[ElicitationOption]
    question: str

class ImageBlock(TypedDict):
    """An inline image attached to a message"""
    data: str
    media_type: str

class ModPanelUpdateArm0(TypedDict):
    """ModPanelUpdate arm 0."""
    elements: list[UiElement]
    op: Literal['set']
    slot: str

class ModPanelUpdateArm1(TypedDict):
    """ModPanelUpdate arm 1."""
    op: Literal['clear']
    slot: str

class ResumableSession(TypedDict):
    """A transcript the daemon can resume into a session"""
    age_secs: NotRequired[int]
    id: str
    title: NotRequired[str | None]

class SessionInfo(TypedDict):
    """One live session as reported by list_sessions"""
    attached: bool
    id: str
    role: str

class UiElementText(TypedDict):
    """UiElement variant `text`."""
    style: UiStyle
    text: str
    type: Literal['text']

class UiElementBox(TypedDict):
    """UiElement variant `box`."""
    children: list[UiElement]
    title: NotRequired[str | None]
    type: Literal['box']

class UiElementButton(TypedDict):
    """UiElement variant `button`."""
    id: str
    label: str
    type: Literal['button']

class WireToolResult(TypedDict):
    """Serializable tool result for the wire protocol"""
    images: NotRequired[list[ImageBlock]]
    is_error: bool
    output: str
    tool_call_id: str

class WsAck(TypedDict):
    """The server's reply to an accepted auth frame"""
    protocol_version: int
    session_id: str

class WsAuth(TypedDict):
    """The first frame on a daemon WebSocket connection"""
    role: NotRequired[str | None]
    session_id: NotRequired[str | None]
    surface: NotRequired[str | None]
    token: str
    version: NotRequired[int | None]

class WsAuthRejected(TypedDict):
    """The server's reply to a rejected auth frame"""
    code: str
    error: str

class WsEventSessionReady(TypedDict):
    """WsEvent variant `session_ready`."""
    event: Literal['session_ready']
    permission_mode: NotRequired[str | None]
    session_id: str

class WsEventIdleWarning(TypedDict):
    """WsEvent variant `idle_warning`."""
    event: Literal['idle_warning']
    message: str

class WsEventSessionClosed(TypedDict):
    """WsEvent variant `session_closed`."""
    event: Literal['session_closed']
    reason: str

class WsEventRateLimited(TypedDict):
    """WsEvent variant `rate_limited`."""
    event: Literal['rate_limited']

class WsRequestQuery(TypedDict):
    """WsRequest variant `query`."""
    id: str
    content: str
    type: Literal['query']

class WsRequestListSessions(TypedDict):
    """WsRequest variant `list_sessions`."""
    id: str
    type: Literal['list_sessions']

class WsRequestResumeSession(TypedDict):
    """WsRequest variant `resume_session`."""
    id: str
    transcript_id: str
    type: Literal['resume_session']

class WsRequestModActivate(TypedDict):
    """WsRequest variant `mod_activate`."""
    id: str
    pressed: str
    type: Literal['mod_activate']

class WsRequestInterrupt(TypedDict):
    """WsRequest variant `interrupt`."""
    id: str
    type: Literal['interrupt']

class WsRequestPing(TypedDict):
    """WsRequest variant `ping`."""
    id: str
    type: Literal['ping']

class WsRequestCommand(TypedDict):
    """WsRequest variant `command`."""
    id: str
    line: str
    type: Literal['command']

class WsRequestPermissionResponse(TypedDict):
    """WsRequest variant `permission_response`."""
    id: str
    decision: PermissionDecision
    type: Literal['permission_response']

class WsRequestElicitationResponse(TypedDict):
    """WsRequest variant `elicitation_response`."""
    id: str
    cancel: NotRequired[bool]
    other_text: NotRequired[str | None]
    selected: NotRequired[list[str]]
    type: Literal['elicitation_response']

class WsResponseQueryOk(TypedDict):
    """WsResponse variant `query_ok`."""
    id: str
    content: str
    type: Literal['query_ok']

class WsResponseStreamChunk(TypedDict):
    """WsResponse variant `stream_chunk`."""
    id: str
    chunk: str
    type: Literal['stream_chunk']

class WsResponseQueryDone(TypedDict):
    """WsResponse variant `query_done`."""
    id: str
    reason: str
    type: Literal['query_done']

class WsResponsePong(TypedDict):
    """WsResponse variant `pong`."""
    id: str
    type: Literal['pong']

class WsResponseCommandResolved(TypedDict):
    """WsResponse variant `command_resolved`."""
    id: str
    command: str
    description: str
    type: Literal['command_resolved']

class WsResponseToolCallStart(TypedDict):
    """WsResponse variant `tool_call_start`."""
    id: str
    call_id: str
    name: str
    summary: str
    type: Literal['tool_call_start']

class WsResponseToolCallEnd(TypedDict):
    """WsResponse variant `tool_call_end`."""
    id: str
    call_id: str
    result: WireToolResult
    type: Literal['tool_call_end']

class WsResponsePermissionRequest(TypedDict):
    """WsResponse variant `permission_request`."""
    id: str
    allow_session: bool
    args: object
    reason: str
    request_id: str
    tool: str
    type: Literal['permission_request']

class WsResponseSessionList(TypedDict):
    """WsResponse variant `session_list`."""
    id: str
    resumable: list[ResumableSession]
    sessions: list[SessionInfo]
    type: Literal['session_list']

class WsResponseSessionResumed(TypedDict):
    """WsResponse variant `session_resumed`."""
    id: str
    session_id: str
    transcript_id: str
    type: Literal['session_resumed']

class WsResponseElicitationRequest(TypedDict):
    """WsResponse variant `elicitation_request`."""
    id: str
    questions: list[ElicitationQuestion]
    request_id: str
    type: Literal['elicitation_request']

class WsResponseNotification(TypedDict):
    """WsResponse variant `notification`."""
    id: str
    message: str
    type: Literal['notification']

class WsResponseModUi(TypedDict):
    """WsResponse variant `mod_ui`."""
    id: str
    elements: list[UiElement]
    type: Literal['mod_ui']

class WsResponseModPanel(TypedDict):
    """WsResponse variant `mod_panel`."""
    id: str
    type: Literal['mod_panel']
    updates: list[ModPanelUpdate]

class WsResponseModRecorded(TypedDict):
    """WsResponse variant `mod_recorded`."""
    id: str
    pressed: str
    type: Literal['mod_recorded']

class WsResponsePermissionRecorded(TypedDict):
    """WsResponse variant `permission_recorded`."""
    id: str
    decision: PermissionDecision
    type: Literal['permission_recorded']

class WsResponseError(TypedDict):
    """WsResponse variant `error`."""
    id: str
    code: str
    message: str
    type: Literal['error']

PermissionDecision = Literal['approve_session', 'approved', 'denied']

UiStyle = Literal['bold', 'dim', 'error', 'notice', 'plain', 'warning']

ModPanelUpdate = ModPanelUpdateArm0 | ModPanelUpdateArm1

UiElement = UiElementText | UiElementBox | UiElementButton

WsEvent = WsEventSessionReady | WsEventIdleWarning | WsEventSessionClosed | WsEventRateLimited

WsRequest = WsRequestQuery | WsRequestListSessions | WsRequestResumeSession | WsRequestModActivate | WsRequestInterrupt | WsRequestPing | WsRequestCommand | WsRequestPermissionResponse | WsRequestElicitationResponse

WsResponse = WsResponseQueryOk | WsResponseStreamChunk | WsResponseQueryDone | WsResponsePong | WsResponseCommandResolved | WsResponseToolCallStart | WsResponseToolCallEnd | WsResponsePermissionRequest | WsResponseSessionList | WsResponseSessionResumed | WsResponseElicitationRequest | WsResponseNotification | WsResponseModUi | WsResponseModPanel | WsResponseModRecorded | WsResponsePermissionRecorded | WsResponseError

DaemonFrame = WsAuth | WsAck | WsAuthRejected | WsRequest | WsResponse | WsEvent

__all__ = [
    "ElicitationOption",
    "ElicitationQuestion",
    "ImageBlock",
    "ModPanelUpdate",
    "PermissionDecision",
    "ResumableSession",
    "SessionInfo",
    "UiElement",
    "UiStyle",
    "WireToolResult",
    "WsAck",
    "WsAuth",
    "WsAuthRejected",
    "WsEvent",
    "WsRequest",
    "WsResponse",
    "DaemonFrame",
]
