"""The codape agent protocol, from Python.

`CodapeRun` drives `codape -p --output-format stream-json` as a subprocess. Its
frames are typed by `codape_sdk.protocol_generated`, generated from
`schemas/protocol-v1.json` — the same source the TypeScript SDK's types and the
CI schema guard use. The daemon's WebSocket frames are typed too
(`codape_sdk.daemon_generated`, from `schemas/daemon-ws-v1.json`); the socket
client for Python is not written yet, and this package does not pretend
otherwise: no dependency is pulled in to half-build one.

Standard library only.
"""

from .daemon import CodapeSession, DaemonError
from .protocol_generated import FRAME_TYPES, ProtocolMessage
from .run import CodapeRun, find_binary

__all__ = [
    "FRAME_TYPES",
    "CodapeRun",
    "CodapeSession",
    "DaemonError",
    "ProtocolMessage",
    "find_binary",
]
__version__ = "0.2.7"
