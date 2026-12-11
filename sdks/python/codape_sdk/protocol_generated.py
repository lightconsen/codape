"""Types for codape-events (stream-json).

Generated from the committed schema by `scripts/gen-sdk-types.py` — edit the
schema, not this file.

A key is `NotRequired` exactly when the schema does not require it: both
protocols add fields without a version bump, so a reader must not demand one.
Unknown keys survive at runtime, and `dict[str, object]` marks a payload the
schema deliberately passes through unmodelled.
"""

from __future__ import annotations

from typing import Literal, NotRequired, TypedDict

class AssistantFrame(TypedDict):
    """An assistant frame: the model's message plus the routing fields the host needs"""
    message: MessageBody
    parent_tool_use_id: NotRequired[str | None]
    session_id: str

class CanUseToolRequest(TypedDict):
    """The can_use_tool body of a ControlRequestFrame"""
    allow_session: NotRequired[bool]
    input: object
    reason: NotRequired[str]
    tool_name: str

class ControlRequestBodyCanUseTool(CanUseToolRequest, TypedDict):
    """ControlRequestBody variant `can_use_tool`."""
    subtype: Literal['can_use_tool']

class ElicitationRequest(TypedDict):
    """The elicitation body of a ControlRequestFrame"""
    questions: list[ElicitationQuestion]

class ControlRequestBodyElicitation(ElicitationRequest, TypedDict):
    """ControlRequestBody variant `elicitation`."""
    subtype: Literal['elicitation']

class ControlRequestFrame(TypedDict):
    """A control_request frame: the agent asks its host to approve a tool call"""
    request: ControlRequestBody
    request_id: str

class ControlResponseBody(TypedDict):
    """The decision object of a successful control response"""
    allow_session: NotRequired[bool]
    behavior: str
    elicitation: NotRequired[ElicitationAnswers | None]
    message: NotRequired[str]

class ControlResponseEnvelope(TypedDict):
    """The response object of a control_response"""
    error: NotRequired[str | None]
    request_id: str
    response: NotRequired[ControlResponseBody | None]
    subtype: str

class ControlResponseFrame(TypedDict):
    """A control_response frame: the host's answer to a ControlRequestFrame"""
    response: ControlResponseEnvelope

class ElicitationAnswer(TypedDict):
    """One question's answer in an ElicitationAnswers"""
    header: str
    other_text: NotRequired[str | None]
    selected: NotRequired[list[str]]

class ElicitationAnswers(TypedDict):
    """The answers to an elicitation, carried by a respond control response"""
    answers: list[ElicitationAnswer]

class ElicitationOption(TypedDict):
    """One offered choice in an elicitation question"""
    description: NotRequired[str]
    label: str

class ElicitationQuestion(TypedDict):
    """One elicitation question, as it crosses the wire"""
    header: str
    multi_select: NotRequired[bool]
    options: list[ElicitationOption]
    question: str

class MessageBody(TypedDict):
    """The message object shared by assistant and user frames"""
    content: list[object]
    role: str

class ModActionFrame(TypedDict):
    """A host's press of a mod's button, on stdin"""
    id: str

class ResultFrame(TypedDict):
    """The result frame: the turn-complete signal"""
    duration_ms: int
    is_error: bool
    num_turns: int
    result: NotRequired[str | None]
    session_id: str
    subtype: str

class StreamEventFrame(TypedDict):
    """A stream_event frame: one raw model streaming event"""
    event: object
    parent_tool_use_id: NotRequired[str | None]
    session_id: str

class SystemFrame(TypedDict):
    """A system frame"""
    session_id: str
    subtype: str

class UserFrame(TypedDict):
    """A user frame"""
    message: MessageBody
    parent_tool_use_id: NotRequired[str | None]
    session_id: str

ControlRequestBody = ControlRequestBodyCanUseTool | ControlRequestBodyElicitation

ProtocolMessage = AssistantFrame | UserFrame | SystemFrame | ResultFrame | StreamEventFrame | ControlRequestFrame | ControlResponseFrame | ModActionFrame

FRAME_TYPES = frozenset({'assistant', 'control_request', 'control_response', 'mod_action', 'result', 'stream_event', 'system', 'user'})

__all__ = [
    "AssistantFrame",
    "CanUseToolRequest",
    "ControlRequestBody",
    "ControlRequestFrame",
    "ControlResponseBody",
    "ControlResponseEnvelope",
    "ControlResponseFrame",
    "ElicitationAnswer",
    "ElicitationAnswers",
    "ElicitationOption",
    "ElicitationQuestion",
    "ElicitationRequest",
    "MessageBody",
    "ModActionFrame",
    "ResultFrame",
    "StreamEventFrame",
    "SystemFrame",
    "UserFrame",
    "ProtocolMessage",
]
