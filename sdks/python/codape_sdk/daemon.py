"""The daemon transport: `codape serve` over its WebSocket.

Same contract as the TypeScript client, same rule set — every frame is described by
`daemon_generated.py`, generated from `schemas/daemon-ws-v1.json`, and this module
invents nothing.

Unlike `codape_sdk.run`, this needs one third-party package, because Python's
standard library has no WebSocket client::

    pip install "codape-sdk[daemon]"      # or: pip install websockets>=13

The dependency is an extra rather than a requirement so that a host driving only
subprocess turns still installs nothing, and the import is deferred to this
module's first use so an unrelated `import codape_sdk` never fails.

Single-threaded by design: one call in flight per session. That is not a limitation
of the wire, it is the shape of a sync client — `query()` reads until its
`query_done`, answering prompts as they arrive, and a second concurrent call would
be stealing that socket's frames. A product driving several sessions opens several
sessions (which is what the daemon expects too: one connection per session).
"""

from __future__ import annotations

import json
import os
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

#: Decisions a host may return for a permission prompt.
PERMISSION_DECISIONS = frozenset({"approved", "approve_session", "denied"})


class DaemonError(RuntimeError):
    """The daemon answered `error`, or refused the connection."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(f"{code}: {message}")
        self.code = code


def _require_websockets() -> Any:
    try:
        from websockets.sync.client import connect  # noqa: PLC0415 - the point of the extra
    except ImportError as error:  # pragma: no cover - depends on the install
        msg = (
            "the daemon transport needs a WebSocket client: install the extra with "
            '`pip install "codape-sdk[daemon]"` (or `pip install websockets>=13`)'
        )
        raise RuntimeError(msg) from error
    return connect


class CodapeSession:
    """One authenticated WebSocket to a codape daemon, holding one session.

    ```python
    from codape_sdk.daemon import CodapeSession

    # <config home> is $CLAUDE_CONFIG_DIR when set, else ~/.codape.
    session = CodapeSession.from_state_file(f"{config_home}/daemon.pid")
    print(session.protocol_version, session.session_id)
    turn = session.query("explain this repository")
    print(turn["answer"], turn["reason"])
    ```
    """

    def __init__(
        self,
        url: str,
        token: str,
        *,
        role: str | None = None,
        session: str | None = None,
        version: int | None = None,
        surface: str | None = None,
        timeout: float = 60.0,
        on_permission: Callable[[dict[str, Any]], str] | None = None,
        on_elicitation: Callable[[dict[str, Any]], dict[str, Any]] | None = None,
        on_raw: Callable[[str, dict[str, Any]], None] | None = None,
    ) -> None:
        self._timeout = timeout
        self._on_permission = on_permission
        self._on_elicitation = on_elicitation
        self._on_raw = on_raw
        self._next_id = 0
        self._history: list[dict[str, Any]] = []
        self._closed = False

        connect = _require_websockets()
        try:
            self._socket = connect(url, open_timeout=timeout)
        except Exception as error:  # noqa: BLE001 - a refused or unreachable daemon
            # Every other failure in this class is a `DaemonError`, so a host can
            # handle "the daemon is not there" the same way it handles "the daemon
            # refused my token" instead of catching whatever the socket layer raised.
            msg = f"could not reach the daemon at {url}: {error}"
            raise DaemonError("unreachable", msg) from error
        auth: dict[str, Any] = {"token": token}
        if role is not None:
            auth["role"] = role
        if session is not None:
            auth["session_id"] = session
        if version is not None:
            auth["version"] = version
        # What the host *is* is the client's to say; what it can present is the
        # transport's. See the TypeScript `DaemonOptions.surface` note.
        if surface:
            auth["surface"] = surface
        self._send(auth)

        # The ack arrives before `session_ready`. An auth failure is not an error
        # frame: the daemon answers `{"error": …}` and closes, and without this the
        # refusal for a held session would look identical to an unreachable host.
        ack = self._recv_frame()
        if ack.get("type") == "_timeout":
            self._socket.close()
            msg = f"the daemon at {url} never answered the auth frame"
            raise DaemonError("timeout", msg)
        if ack.get("type") == "_closed":
            msg = f"the daemon closed the connection during auth at {url}"
            raise DaemonError("closed", msg)
        if "error" in ack:
            # The refusal carries a machine-readable code (`session_busy` is retryable,
            # `unauthorized` is not). A daemon from before that field lands on "auth",
            # which is the honest fallback: refused, reason unpinned.
            self._socket.close()
            msg = str(ack["error"])
            raise DaemonError(str(ack.get("code") or "auth"), msg)
        if "session_id" not in ack:
            self._socket.close()
            msg = f"the daemon's first frame was not an auth ack: {ack!r}"
            raise DaemonError("protocol", msg)
        self.session_id: str = str(ack["session_id"])
        self.protocol_version: int = int(ack.get("protocol_version") or 0)

        # Consume `session_ready` so a caller's first read is a reply. A daemon
        # that never sends it is still usable, so this is opportunistic.
        self._wait_event("session_ready")

    @classmethod
    def from_state_file(
        cls, path: str | os.PathLike[str], **overrides: Any
    ) -> "CodapeSession":
        """Connect through the daemon's state file, the way a local editor does.

        The file is `<config home>/daemon.pid` — `$CLAUDE_CONFIG_DIR/daemon.pid` when
        that variable points the config elsewhere (what an isolated run does), and
        `~/.codape/daemon.pid` only when it does not.

        The file records `{pid, address, token, version}`. A file **without**
        `version` predates versioning: it means *unknown*, so nothing is declared
        and the server's own answer governs — assuming 1 would be claiming frames
        that build never had.
        """
        state = json.loads(Path(path).read_text(encoding="utf-8"))
        address = state.get("address")
        if not address:
            msg = f"{path}: the daemon recorded no address"
            raise ValueError(msg)
        token = state.get("token") or (os.environ.get("CODAPE_API_KEYS") or "").split(",")[0].strip()
        if not token:
            msg = f"{path}: no token recorded, and CODAPE_API_KEYS is unset"
            raise ValueError(msg)
        options: dict[str, Any] = {"url": f"ws://{address}", "token": str(token)}
        if state.get("version") is not None:
            options["version"] = state["version"]
        options.update(overrides)
        return cls(**options)

    # ── reading ────────────────────────────────────────────────────────────

    @property
    def frames(self) -> tuple[dict[str, Any], ...]:
        """Every frame seen so far, oldest first."""
        return tuple(self._history)

    def stream(self) -> Iterator[dict[str, Any]]:
        """Yield frames as they arrive, answering prompts inline."""
        while not self._closed:
            frame = self._recv_frame()
            self._record(frame)
            kind = frame.get("type")
            if kind == "_closed":
                return
            if kind and kind != "_timeout":
                yield frame

    def wait_for(
        self,
        match: Callable[[dict[str, Any]], bool],
        timeout: float | None = None,
    ) -> dict[str, Any]:
        """The first frame matching `match`, from history or from the socket."""
        for frame in self._history:
            if match(frame):
                return frame
        while not self._closed:
            frame = self._recv_frame(timeout)
            self._record(frame)
            kind = frame.get("type")
            if kind == "error":
                raise DaemonError(str(frame.get("code")), str(frame.get("message")))
            if kind == "_timeout":
                recent = [self.kind_of(item) for item in self._history[-4:]]
                msg = f"no frame matched within {timeout or self._timeout}s (last: {recent})"
                raise TimeoutError(msg)
            if kind == "_closed":
                raise DaemonError("closed", "the daemon closed the socket")
            if match(frame):
                return frame

    # ── one turn ───────────────────────────────────────────────────────────

    def query(
        self,
        prompt: str,
        on_frame: Callable[[dict[str, Any]], None] | None = None,
    ) -> dict[str, Any]:
        """Ask one question; returns `{answer, reason, frames}`.

        The frame list is everything that arrived while the turn was in flight,
        not just frames carrying this request's id: a permission prompt answered
        mid-turn is acknowledged under the **prompt's** id, and dropping those
        would hide the proof that the answer landed.
        """
        request_id = self._new_id()
        collected: list[dict[str, Any]] = []
        chunks: list[str] = []
        self._send({"id": request_id, "type": "query", "content": prompt})
        while True:
            frame = self._recv_frame()
            self._record(frame)
            collected.append(frame)
            if on_frame is not None:
                on_frame(frame)
            kind = frame.get("type")
            if kind == "stream_chunk":
                chunks.append(str(frame.get("chunk") or ""))
            if kind == "error":
                raise DaemonError(str(frame.get("code")), str(frame.get("message")))
            if kind in {"_closed",}:
                raise DaemonError("closed", "the daemon closed the socket mid-turn")
            if kind == "_timeout":
                msg = f"the daemon sent nothing for {self._timeout}s during {request_id}"
                raise TimeoutError(msg)
            if kind == "query_done" and frame.get("id") == request_id:
                return {
                    "answer": "".join(chunks),
                    "reason": str(frame.get("reason") or "unknown"),
                    "frames": collected,
                }

    # ── requests ───────────────────────────────────────────────────────────

    def sessions(self) -> dict[str, list[dict[str, Any]]]:
        """`{sessions, resumable}`: what is live, and what can be resumed."""
        frame = self._call({"type": "list_sessions"}, {"session_list"})
        return {
            "sessions": list(frame.get("sessions") or []),
            "resumable": list(frame.get("resumable") or []),
        }

    def resume(self, transcript_id: str) -> str:
        """Turn a transcript into a new, *detached* session; returns its id."""
        frame = self._call(
            {"type": "resume_session", "transcript_id": transcript_id},
            {"session_resumed"},
        )
        return str(frame["session_id"])

    def interrupt(self) -> str:
        """Stop this session's running turn. `nothing running` when idle."""
        frame = self._call({"type": "interrupt"}, {"query_done"})
        return str(frame.get("reason") or "unknown")

    def ping(self) -> bool:
        return self._call({"type": "ping"}, {"pong"}).get("type") == "pong"

    def resolve_command(self, line: str) -> dict[str, str]:
        """Ask whether this session's role may run `line`. The server decides."""
        frame = self._call({"type": "command", "line": line}, {"command_resolved"})
        return {
            "command": str(frame.get("command") or ""),
            "description": str(frame.get("description") or ""),
        }

    # ── answers ────────────────────────────────────────────────────────────

    def answer_permission(self, request_id: str, decision: str) -> None:
        """Answer a `permission_request`, naming **its** id as the request id."""
        if decision not in PERMISSION_DECISIONS:
            msg = f"unknown permission decision {decision!r}; expected one of {sorted(PERMISSION_DECISIONS)}"
            raise ValueError(msg)
        self._send({"id": request_id, "type": "permission_response", "decision": decision})

    def answer_elicitation(
        self,
        request_id: str,
        selected: list[str],
        other_text: str | None = None,
    ) -> None:
        self._send(
            {
                "id": request_id,
                "type": "elicitation_response",
                "selected": selected,
                "other_text": other_text,
                "cancel": False,
            }
        )

    def cancel_elicitation(self, request_id: str) -> None:
        """Decline a question; the turn proceeds without the answer."""
        self._send({"id": request_id, "type": "elicitation_response", "cancel": True})

    def press(self, button_id: str) -> None:
        """Press a mod's button. Nothing is awaited.

        The mod's answer arrives as `mod_ui` / `mod_panel` frames after
        `mod_recorded`, so read them with `wait_for` or from `query(on_frame=…)`.
        """
        self._send({"id": self._new_id(), "type": "mod_activate", "pressed": button_id})

    # ── lifecycle ──────────────────────────────────────────────────────────

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        self._socket.close()

    def __enter__(self) -> "CodapeSession":
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    # ── internals ──────────────────────────────────────────────────────────

    def _new_id(self) -> str:
        self._next_id += 1
        return f"sdk_{self._next_id}"

    def _send(self, payload: dict[str, Any]) -> None:
        if self._closed:
            msg = "the session is closed"
            raise DaemonError("closed", msg)
        if self._on_raw is not None:
            # Before the socket call: what the client *decided* to put on the wire is
            # the assertion a host usually wants, and a send that failed should still
            # appear in the record.
            self._on_raw("out", payload)
        self._socket.send(json.dumps(payload, separators=(",", ":")))

    def _recv_frame(self, timeout: float | None = None) -> dict[str, Any]:
        """One frame, or a sentinel for "nothing arrived" / "the socket is gone".

        `{"type": "_timeout"}` and `{"type": "_closed"}` are loop signals, never
        recorded into history: a caller reading `frames` must see only what the
        daemon actually sent. An unparseable line returns `{}`, which the reader
        skips — the tolerant-reader rule, applied at the frame level.
        """
        try:
            raw = self._socket.recv(timeout=timeout or self._timeout)
        except TimeoutError:
            return {"type": "_timeout"}
        except Exception:  # noqa: BLE001 - any other failure means the socket is gone
            return {"type": "_closed"}
        if isinstance(raw, bytes):
            raw = raw.decode("utf-8", errors="replace")
        try:
            value = json.loads(str(raw))
        except json.JSONDecodeError:
            return {}
        if not isinstance(value, dict):
            return {}
        # Reported here, before `_record` filters and before the handshake consumes
        # the frame: the auth ack used to be swallowed by `__init__` and never
        # reached `frames`, so the one frame a host most needs to validate was the
        # one it could not see without reaching into this class's privates.
        # The loop sentinels are deliberately absent — they are this client's
        # signalling, not the daemon's traffic.
        if self._on_raw is not None:
            self._on_raw("in", value)
        return value

    def _record(self, frame: dict[str, Any]) -> None:
        if not frame or frame.get("type") in {"_timeout", "_closed"}:
            return
        self._history.append(frame)
        if frame.get("type") == "permission_request":
            self._answer_permission_prompt(frame)
        if frame.get("type") == "elicitation_request":
            self._answer_elicitation_prompt(frame)

    def _answer_permission_prompt(self, frame: dict[str, Any]) -> None:
        if self._on_permission is None:
            return
        try:
            self.answer_permission(str(frame["request_id"]), self._on_permission(frame))
        except Exception as error:  # noqa: BLE001 - a host handler may raise anything
            # Leaving a prompt unanswered holds the turn open forever; refusing it
            # is the same answer a host that cannot prompt should give.
            self.answer_permission(str(frame.get("request_id", "")), "denied")
            del error

    def _answer_elicitation_prompt(self, frame: dict[str, Any]) -> None:
        if self._on_elicitation is None:
            return
        request_id = str(frame.get("request_id", ""))
        try:
            answer = self._on_elicitation(frame)
        except Exception:  # noqa: BLE001
            self.cancel_elicitation(request_id)
            return
        if answer.get("cancel"):
            self.cancel_elicitation(request_id)
        else:
            self.answer_elicitation(
                request_id,
                list(answer.get("selected") or []),
                answer.get("other_text"),
            )

    def _call(self, kind: dict[str, Any], terminal: set[str]) -> dict[str, Any]:
        request_id = self._new_id()
        self._send({"id": request_id, **kind})
        while True:
            frame = self._recv_frame()
            self._record(frame)
            frame_type = frame.get("type")
            if frame_type == "_closed":
                msg = f"the daemon closed the socket before answering {kind.get('type')}"
                raise DaemonError("closed", msg)
            if frame_type == "_timeout":
                msg = f"the daemon never answered {kind.get('type')} within {self._timeout}s"
                raise TimeoutError(msg)
            if frame_type == "error":
                raise DaemonError(str(frame.get("code")), str(frame.get("message")))
            if frame_type in terminal:
                return frame

    def _wait_event(self, name: str) -> None:
        """Best-effort wait for a `session_ready`-style event.

        Reads through `_recv_frame` rather than the socket directly: the socket call
        was a second way into the client that bypassed the single read path, so the
        handshake event this waits for never reached `on_raw` — the exact blind spot
        the observer exists to close. One funnel also keeps the loop sentinels out of
        `_record` for free.
        """
        frame = self._recv_frame(5)
        if not frame or frame.get("type") in {"_timeout", "_closed"}:
            return
        self._record(frame)

    @staticmethod
    def kind_of(frame: dict[str, Any]) -> str:
        """`type` for a response, `event` for an event — the field to switch on."""
        return str(frame.get("type") or frame.get("event") or "frame")

