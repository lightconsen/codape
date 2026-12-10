"""The subprocess transport: `codape -p --output-format stream-json`, driven over stdio.

A wrapper, not a second protocol: every frame read or written is described by
`protocol_generated.py`, generated from `schemas/protocol-v1.json`. The rules
implemented here are the reader rules in docs/agent-protocol.md — skip what you
do not know, echo the request id, one `result` closes a turn — plus two things a
real subprocess forces on any host: the child's stderr must be drained or it
deadlocks the child, and stdin must be closed once the turn is over or the run
waits for input that will never come.

Standard library only, on purpose: a wrapper that pulls in a dependency tree
transmits that tree to every surface built on it.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import threading
from collections.abc import Callable, Iterator
from typing import Any

from .protocol_generated import (
    FRAME_TYPES,
    ControlRequestFrame,
    ProtocolMessage,
    ResultFrame,
    SystemFrame,
)

#: The frame kinds the protocol's root union can carry. A line whose `type` is not
#: one of these is skipped, never raised — both protocols add frame kinds without a
#: version bump, and a host that died on one would break the moment the agent grew
#: a notice. The set is generated from `schemas/protocol-v1.json` rather than
#: curated here so a new kind cannot be silently dropped by a stale list.
KNOWN_FRAME_TYPES = FRAME_TYPES

Approval = str  # "allow" | "allow_session" | "deny"
Elicitation = dict[str, Any]  # {"behavior": "respond", "answers": [...]} | {"behavior": "cancel"}

_STDERR_TAIL = 16_384


class CodapeRun:
    """One running `codape` turn.

    ```python
    from codape_sdk import CodapeRun

    run = CodapeRun("explain this repo", cwd="/path/to/workspace")
    for frame in run.frames():
        if frame["type"] == "assistant":
            print(run.text_of(frame))
    print(run.result)   # the one closing frame
    ```

    `on_approval` / `on_elicitation` answer the agent's requests as they arrive;
    without them the requests still appear in the stream, and the turn waits —
    that waiting is the documented behaviour, not a hang: a tool nobody approved
    is not run, and a question nobody answered is left open.
    """

    def __init__(
        self,
        prompt: str,
        *,
        bin: str | os.PathLike[str] | None = None,  # noqa: A002 - the protocol's own name
        cwd: str | os.PathLike[str] | None = None,
        env: dict[str, str] | None = None,
        inherit_env: bool = True,
        args: list[str] | None = None,
        argv: list[str] | None = None,
        on_approval: Callable[[ControlRequestFrame], Approval] | None = None,
        on_elicitation: Callable[[ControlRequestFrame], Elicitation] | None = None,
        on_raw: Callable[[str, str], None] | None = None,
    ) -> None:
        self._on_approval = on_approval
        self._on_elicitation = on_elicitation
        self._on_raw = on_raw
        self._stderr = ""
        self._stderr_lock = threading.Lock()
        self._saw_result = False
        self._handshake: SystemFrame | None = None
        self._result: ResultFrame | None = None

        program = str(bin or os.environ.get("CODAPE_BIN") or "codape")
        argv = argv or [
            program,
            "-p",
            "--output-format",
            "stream-json",
            *(args or []),
            prompt,
        ]
        environment = dict(env or {}) if not inherit_env else {**dict(os.environ), **(env or {})}
        self.child = subprocess.Popen(  # noqa: S603 - no shell, the binary is the caller's
            argv,
            cwd=cwd,
            env=environment,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        # An unread stderr pipe fills at ~64 KiB and the child blocks on its next
        # write, which presents as a run that never ends. Drained in the
        # background, tail kept for diagnostics.
        self._drain = threading.Thread(target=self._pump_stderr, daemon=True)
        self._drain.start()

    # ── reading ────────────────────────────────────────────────────────────

    def frames(self) -> Iterator[ProtocolMessage]:
        """Every frame, in order, answering control requests as they arrive.

        Lines that are not JSON, not objects, carry no `type`, or name a kind this
        build does not model are skipped. A second `result` is dropped: the agent
        promises exactly one per turn, and forwarding two would let a caller end a
        turn twice.
        """
        stdout = self.child.stdout
        if stdout is None:  # pragma: no cover - Popen with PIPE
            return
        for line in stdout:
            frame = self._on_line(line)
            if frame is not None:
                yield frame

    def _on_line(self, line: str) -> ProtocolMessage | None:
        # Reported before the tolerant-reader rules, so a host sees what the protocol
        # dropped and not only what it kept: a non-JSON line, an object with no
        # `type`, a frame kind from a future version.
        if self._on_raw is not None:
            self._on_raw("in", line)
        stripped = line.strip()
        if not stripped:
            return None
        try:
            value = json.loads(stripped)
        except json.JSONDecodeError:
            return None
        if not isinstance(value, dict):
            return None
        kind = value.get("type")
        if not isinstance(kind, str) or kind not in KNOWN_FRAME_TYPES:
            return None

        if kind == "system" and value.get("subtype") == "init" and self._handshake is None:
            self._handshake = value  # type: ignore[assignment]
        if kind == "result":
            if self._saw_result:
                return None
            self._saw_result = True
            self._result = value  # type: ignore[assignment]
        if kind == "control_request":
            self._answer_request(value)  # type: ignore[arg-type]

        # After the closing frame the run has nothing left to ask, and a headless
        # codape holds its stdin open to see whether the host has more input.
        # Without this half-close the process waits for an EOF nobody sends.
        if kind == "result":
            self._close_stdin()
        return value  # type: ignore[return-value]

    def _answer_request(self, request: ControlRequestFrame) -> None:
        body = request.get("request") or {}
        subtype = body.get("subtype") if isinstance(body, dict) else None
        request_id = request["request_id"]
        try:
            if subtype == "can_use_tool" and self._on_approval is not None:
                self.answer(request_id, {"behavior": self._on_approval(request)})
            elif subtype == "elicitation" and self._on_elicitation is not None:
                self.answer(request_id, self._on_elicitation(request))
        except Exception as error:  # noqa: BLE001 - a host handler may raise anything
            # Say so rather than going silent: the agent fails the call closed on
            # an error answer, which is the safe outcome of a host that cannot
            # decide.
            self.refuse(request_id, f"{type(error).__name__}: {error}")

    # ── writing ────────────────────────────────────────────────────────────

    def answer(self, request_id: str, body: dict[str, Any]) -> None:
        """Answer a `control_request`, echoing its id."""
        behavior = body.get("behavior")
        if behavior in ("allow", "allow_session", "deny"):
            payload = {"behavior": behavior, "message": body.get("message", "")}
        elif behavior == "cancel":
            payload = {"behavior": "cancel", "message": ""}
        else:
            payload = {
                "behavior": "respond",
                "message": body.get("message", ""),
                "elicitation": {"answers": body.get("answers", [])},
            }
        self._write(
            {
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": request_id,
                    "response": payload,
                },
            }
        )

    def refuse(self, request_id: str, error: str) -> None:
        """Report that this host could not answer; the agent fails the call closed."""
        self._write(
            {
                "type": "control_response",
                "response": {"subtype": "error", "request_id": request_id, "error": error},
            }
        )

    def press(self, button_id: str) -> None:
        """Press a mod's button.

        Nothing is awaited: a press answers no request, and the mod's handler
        result arrives on `frames()` as new `mod_ui` / `mod_panel` frames. The
        agent routes presses only while a turn is running.
        """
        self._write({"type": "mod_action", "id": button_id})

    # ── lifecycle ──────────────────────────────────────────────────────────

    @property
    def handshake(self) -> SystemFrame | None:
        """The `system`/`init` frame, once it has been read.

        Read it by iterating `frames()` first: the handshake is the first frame,
        so a host that wants the capability map before deciding anything should
        take the first item of the iterator.
        """
        return self._handshake

    @property
    def result(self) -> ResultFrame | None:
        return self._result

    @property
    def capabilities(self) -> dict[str, bool]:
        handshake = self._handshake or {}
        raw = handshake.get("capabilities", {})
        return {key: bool(value) for key, value in raw.items()} if isinstance(raw, dict) else {}

    @staticmethod
    def text_of(frame: dict[str, Any]) -> str:
        """The assistant text a frame carries, concatenated."""
        content = (frame.get("message") or {}).get("content") or []
        return "".join(
            block["text"]
            for block in content
            if isinstance(block, dict) and block.get("type") == "text"
            and isinstance(block.get("text"), str)
        )

    @property
    def stderr_text(self) -> str:
        """The run's stderr, most recent last (truncated to a tail)."""
        with self._stderr_lock:
            return self._stderr

    def wait(self, timeout: float | None = None) -> int:
        """Wait for the process; the turn is over once a `result` was read."""
        try:
            return self.child.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.close()
            return self.child.wait()

    def close(self) -> None:
        """Stop the run. An already-exited process is not an error."""
        self._close_stdin()
        if self.child.poll() is None:
            self.child.terminate()
            try:
                self.child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait()

    def __enter__(self) -> CodapeRun:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    # ── internals ──────────────────────────────────────────────────────────

    def _write(self, value: dict[str, Any]) -> None:
        stdin = self.child.stdin
        if stdin is None or stdin.closed:
            return
        payload = json.dumps(value, separators=(",", ":")) + "\n"
        if self._on_raw is not None:
            self._on_raw("out", payload)
        stdin.write(payload)
        stdin.flush()

    def _close_stdin(self) -> None:
        stdin = self.child.stdin
        if stdin is not None and not stdin.closed:
            try:
                stdin.close()
            except OSError:  # pragma: no cover - the child may have died already
                pass

    def _pump_stderr(self) -> None:
        stderr = self.child.stderr
        if stderr is None:
            return
        for line in stderr:
            with self._stderr_lock:
                self._stderr += line
                if len(self._stderr) > 2 * _STDERR_TAIL:
                    self._stderr = self._stderr[-_STDERR_TAIL:]


def find_binary() -> str | None:
    """Where a `codape` executable is, for callers that want to check first."""
    return shutil.which(os.environ.get("CODAPE_BIN", "codape"))
