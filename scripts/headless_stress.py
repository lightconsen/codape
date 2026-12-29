#!/usr/bin/env python3
"""Synthetic interruption and protocol stress tests for the headless binary.

Each scenario points a real `codape -p --output-format stream-json` run at a
local mock Anthropic server that misbehaves in one specific way, then asserts
how the run must end. The point is to catch engine regressions on paths a
benchmark rarely reaches deterministically: a stream cut mid-answer, a reset
or truncated chunk, malformed SSE, an empty 200, a transient 429 or in-flight
402, a `max_tokens` stop, an oversized tool output, an unanswered elicitation
at stdin EOF, and SIGTERM mid-turn.

Usage:
  cargo build --locked --bin codape
  python3 scripts/headless_stress.py [scenario ...]

Environment:
  CODAPE_BIN   binary to exercise (default target/debug/codape)

Exit status is 0 only when every selected scenario matches its expectation.
"""

from __future__ import annotations

import http.server
import json
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("CODAPE_BIN", ROOT / "target/debug/codape"))
STATE = {"mode": "normal", "count": 0, "lock": threading.Lock()}
PORT = 0


def sse_text(text: str, stop_reason: str = "end_turn") -> str:
    escaped = json.dumps(text)
    return (
        "event: content_block_start\n"
        'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
        "event: content_block_delta\n"
        f'data: {{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{escaped}}}}}\n\n'
        "event: content_block_stop\n"
        'data: {"type":"content_block_stop","index":0}\n\n'
        "event: message_delta\n"
        f'data: {{"type":"message_delta","delta":{{"stop_reason":"{stop_reason}"}},"usage":{{"input_tokens":10,"output_tokens":20}}}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


def sse_tool(tool_id: str, name: str, input_obj: dict) -> str:
    partial = json.dumps(json.dumps(input_obj))
    return (
        "event: content_block_start\n"
        f'data: {{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"{tool_id}","name":"{name}","input":{{}}}}}}\n\n'
        "event: content_block_delta\n"
        f'data: {{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":{partial}}}}}\n\n'
        "event: content_block_stop\n"
        'data: {"type":"content_block_stop","index":0}\n\n'
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":10,"output_tokens":20}}\n\n'
        "event: message_stop\n"
        'data: {"type":"message_stop"}\n\n'
    )


def json_message(text: str, stop_reason: str = "end_turn") -> str:
    return json.dumps(
        {
            "id": "msg_stress",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-6",
            "content": [{"type": "text", "text": text}],
            "stop_reason": stop_reason,
            "stop_sequence": None,
            "usage": {"input_tokens": 10, "output_tokens": 20},
        }
    )


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *args: object) -> None:
        pass

    def _send_sse(self, sse: str) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(sse.encode())
        self.wfile.flush()

    def _send_json(
        self, status: int, payload: dict, extra_headers: dict | None = None
    ) -> None:
        raw = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        for key, value in (extra_headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(raw)
        self.wfile.flush()

    def do_POST(self) -> None:  # noqa: N802 - stdlib handler name
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode("utf-8", "replace")
        try:
            req = json.loads(body)
        except Exception:
            req = {}
        streaming = req.get("stream", True)
        with STATE["lock"]:
            STATE["count"] += 1
            n = STATE["count"]
        mode = STATE["mode"]

        def reply_text(text: str, stop_reason: str = "end_turn") -> None:
            if streaming:
                self._send_sse(sse_text(text, stop_reason))
            else:
                self._send_json(200, json.loads(json_message(text, stop_reason)))

        if mode == "outage_retry_bounded":
            # The first request succeeds with a tool call so the session holds
            # work (the outage allowance only applies then); every follow-up
            # gets the upstream-unavailable 429. With CODAPE_OUTAGE_RETRIES=1
            # the engine retries exactly once and then ends the run.
            if n == 1:
                if streaming:
                    return self._send_sse(
                        sse_tool("tool_outage", "Bash", {"command": "echo outage"})
                    )
                return self._send_json(
                    200,
                    {
                        "id": "msg_tool",
                        "type": "message",
                        "role": "assistant",
                        "content": [
                            {
                                "type": "tool_use",
                                "id": "tool_outage",
                                "name": "Bash",
                                "input": {"command": "echo outage"},
                            }
                        ],
                        "stop_reason": "tool_use",
                        "stop_sequence": None,
                        "usage": {"input_tokens": 10, "output_tokens": 20},
                    },
                )
            return self._send_json(
                429,
                {
                    "type": "error",
                    "error": {
                        "type": "rate_limit_error",
                        "message": "Upstream model provider is temporarily unavailable. Please try again in a moment.",
                    },
                },
            )
        if mode == "retry_429" and n == 1:
            return self._send_json(
                429,
                {
                    "type": "error",
                    "error": {"type": "rate_limit_error", "message": "Rate limited, retry later"},
                },
                {"Retry-After": "1"},
            )
        if mode == "in_flight_402" and n == 1:
            return self._send_json(
                402,
                {
                    "type": "error",
                    "error": {
                        "type": "invalid_request_error",
                        "message": "in_flight_budget_exhausted: Retry after in-flight requests settle",
                    },
                },
            )
        if mode == "empty_200" and n == 1:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if mode == "drop_mid_stream" and n == 1:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                self.wfile.write(
                    b'event: content_block_start\ndata: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
                )
                self.wfile.write(
                    b'event: content_block_delta\ndata: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial answer that gets cut"}}\n\n'
                )
                self.wfile.flush()
                try:
                    self.connection.shutdown(socket.SHUT_RDWR)
                except Exception:
                    pass
                self.connection.close()
            except Exception:
                pass
            return
        if mode == "drop_rst" and n == 1:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                self.wfile.write(
                    b'event: content_block_start\ndata: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
                )
                self.wfile.write(
                    b'event: content_block_delta\ndata: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial answer before reset"}}\n\n'
                )
                self.wfile.flush()
                self.connection.setsockopt(
                    socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0)
                )
                self.connection.close()
            except Exception:
                pass
            return
        if mode == "drop_chunked" and n == 1:
            first = (
                b'event: content_block_start\ndata: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
                b'event: content_block_delta\ndata: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial before truncated chunk"}}\n\n'
            )
            try:
                self.connection.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                )
                self.connection.sendall(f"{len(first):x}\r\n".encode() + first + b"\r\n")
                self.connection.setsockopt(
                    socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0)
                )
                self.connection.close()
            except Exception:
                pass
            return
        if mode == "malformed_sse" and n == 1:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                self.wfile.write(b"event: content_block_delta\ndata: {not valid json\n\n")
                self.wfile.flush()
                self.connection.close()
            except Exception:
                pass
            return
        if mode == "sigterm_slow":
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                self.wfile.write(
                    b'event: content_block_start\ndata: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
                )
                self.wfile.flush()
                for i in range(300):
                    chunk = json.dumps(f"chunk {i} ")
                    self.wfile.write(
                        f'event: content_block_delta\ndata: {{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{chunk}}}}}\n\n'.encode()
                    )
                    self.wfile.flush()
                    time.sleep(0.3)
            except Exception:
                pass
            return
        if mode == "max_tokens_stop" and n == 1:
            return reply_text("cut off at the ceiling", "max_tokens")
        if mode == "big_tool_output" and n == 1:
            if streaming:
                sse = sse_tool(
                    "tool_big",
                    "Bash",
                    {"command": "python3 -c \"print('x'*2000000)\""},
                )
                return self._send_sse(sse)
            return self._send_json(
                200,
                {
                    "id": "msg_tool",
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "tool_big",
                            "name": "Bash",
                            "input": {"command": "python3 -c \"print('x'*2000000)\""},
                        }
                    ],
                    "stop_reason": "tool_use",
                    "stop_sequence": None,
                    "usage": {"input_tokens": 10, "output_tokens": 20},
                },
            )
        if mode == "elicitation_eof":
            return reply_text("Which option do you want?")
        return reply_text("OK done.")


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def parse_frames(out: str) -> list[dict]:
    frames = []
    for line in out.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            frames.append(json.loads(line))
        except Exception:
            pass
    return frames


def run_scenario(
    name: str,
    mode: str,
    prompt: str = "hello",
    timeout: float = 30,
    terminate_after: float | None = None,
    env_extra: dict[str, str] | None = None,
) -> dict:
    STATE["mode"] = mode
    STATE["count"] = 0
    tmp = tempfile.mkdtemp(prefix="codape-stress-")
    cfg = os.path.join(tmp, "cfg")
    os.makedirs(cfg)
    with open(os.path.join(cfg, "settings.json"), "w") as handle:
        handle.write('{"config_version": 4, "telemetry_enabled": false}')
    env = dict(os.environ)
    for key in (
        "CODAPE_API_KEY",
        "CODAPE_AUTH_TOKEN",
        "CODAPE_BASE_URL",
        "CODAPE_MODEL",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_MODEL",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "OPENAI_MODEL",
        "CODAPE_CONTEXT_WINDOW",
        "CODAPE_OUTAGE_RETRIES",
        "CODAPE_OUTAGE_RETRY_BASE_MS",
        "CODAPE_OUTAGE_RETRY_CEILING_MS",
    ):
        env.pop(key, None)
    env.update(
        {
            "ANTHROPIC_API_KEY": "mock",
            "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{PORT}",
            "ANTHROPIC_MODEL": "claude-sonnet-4-6",
            "CLAUDE_CONFIG_DIR": cfg,
            "CODAPE_LOG": "off",
            "NO_COLOR": "1",
            "CODAPE_SANDBOX": "off",
        }
    )
    if env_extra:
        env.update(env_extra)
    started = time.time()
    proc = subprocess.Popen(
        [
            str(BINARY),
            "-p",
            "--output-format",
            "stream-json",
            "--dangerously-skip-permissions",
            "--no-session-persistence",
            "--no-telemetry",
            prompt,
        ],
        cwd=tmp,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if terminate_after is not None:
        time.sleep(terminate_after)
        proc.send_signal(signal.SIGTERM)
    timed_out = False
    try:
        out, err = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        proc.kill()
        out, err = proc.communicate()
    elapsed = round(time.time() - started, 2)
    rc = proc.returncode
    frames = parse_frames(out)
    results = [frame for frame in frames if frame.get("type") == "result"]
    last = results[-1] if results else None
    summary: dict = {
        "name": name,
        "mode": mode,
        "elapsed_s": elapsed,
        "rc": rc,
        "timed_out": timed_out,
        "requests": STATE["count"],
        "frames": len(frames),
        "result": None
        if last is None
        else {
            "subtype": last.get("subtype"),
            "is_error": last.get("is_error"),
            "num_turns": last.get("num_turns"),
            "error": (last.get("error") or "")[:160],
            "result": (last.get("result") or "")[:160],
        },
    }
    if "interrupted" in out:
        summary["saw_interrupted"] = True
    if "retrying this request" in out:
        summary["saw_outage_retry_notice"] = True
    if err.strip():
        summary["stderr_tail"] = err.strip()[-200:]
    shutil.rmtree(tmp, ignore_errors=True)
    return summary


def expected_failures(name: str, summary: dict) -> list[str]:
    """Return the ways `summary` violates the contract for `name`."""
    failures: list[str] = []
    if summary["timed_out"]:
        failures.append("timed out")
    result = summary.get("result")
    if result is None:
        failures.append("no result frame")
        return failures
    subtype = result.get("subtype")
    is_error = bool(result.get("is_error"))
    text = result.get("result") or ""
    error = result.get("error") or ""
    requests = summary["requests"]

    if name == "normal":
        if summary["rc"] != 0:
            failures.append(f"rc={summary['rc']}")
        if subtype != "success" or is_error:
            failures.append(f"expected success, got {subtype} error={is_error}")
        if requests != 1:
            failures.append(f"expected 1 request, got {requests}")
        if "OK done." not in text:
            failures.append(f"missing answer text: {text!r}")
    elif name == "elicitation_eof":
        if summary["rc"] != 0:
            failures.append(f"rc={summary['rc']}")
        if subtype != "success" or is_error:
            failures.append(f"expected success, got {subtype} error={is_error}")
        if "Which option" not in text:
            failures.append(f"missing answer text: {text!r}")
    elif name == "sigterm_mid_turn":
        if summary["rc"] == 0:
            failures.append("SIGTERM should not look like a clean exit")
        if subtype not in ("interrupted",) and not summary.get("saw_interrupted"):
            failures.append(f"expected interrupted, got {subtype}")
    elif name == "drop_mid_stream":
        if summary["rc"] != 0:
            failures.append(f"rc={summary['rc']}")
        if subtype != "success" or is_error:
            failures.append(f"expected recovered success, got {subtype} error={is_error}")
        if requests < 2:
            failures.append(f"expected a retry request, got {requests}")
        if "partial answer that gets cut" not in text or "OK done." not in text:
            failures.append(f"expected partial + retry answer: {text!r}")
    elif name in ("drop_rst", "drop_chunked"):
        if subtype != "error_stream_interrupted" or not is_error:
            failures.append(f"expected error_stream_interrupted, got {subtype} error={is_error}")
        if not summary.get("saw_interrupted"):
            failures.append("missing interrupted frame/notice")
        want = (
            "partial answer before reset"
            if name == "drop_rst"
            else "partial before truncated chunk"
        )
        if want not in text:
            failures.append(f"partial text lost: {text!r}")
    elif name in ("malformed_sse", "empty_200"):
        if subtype != "error_during_execution" or not is_error:
            failures.append(f"expected error_during_execution, got {subtype} error={is_error}")
        if "error decoding response body" not in error:
            failures.append(f"unexpected error: {error!r}")
    elif name in ("retry_429", "in_flight_402"):
        if summary["rc"] != 0:
            failures.append(f"rc={summary['rc']}")
        if subtype != "success" or is_error:
            failures.append(f"expected success after retry, got {subtype} error={is_error}")
        if requests < 2:
            failures.append(f"expected a retry request, got {requests}")
        if "OK done." not in text:
            failures.append(f"missing answer text: {text!r}")
    elif name == "max_tokens_stop":
        if subtype != "success" or is_error:
            failures.append(f"expected success, got {subtype} error={is_error}")
        if requests < 2:
            failures.append(f"expected a doubled-ceiling retry, got {requests} requests")
        if "cut off at the ceiling" not in text or "OK done." not in text:
            failures.append(f"unexpected answer: {text!r}")
    elif name == "big_tool_output":
        if subtype != "success" or is_error:
            failures.append(f"expected success, got {subtype} error={is_error}")
        if requests < 2:
            failures.append(f"expected tool round-trip, got {requests} requests")
        if "OK done." not in text:
            failures.append(f"missing final answer: {text!r}")
    elif name == "outage_retry_bounded":
        if not summary.get("saw_outage_retry_notice"):
            failures.append("missing 'retrying this request' notice")
        if subtype != "error_during_execution" or not is_error:
            failures.append(
                f"expected bounded outage to end in error_during_execution, got {subtype} error={is_error}"
            )
        if requests < 6:
            failures.append(f"expected tool round-trip + retries, got {requests} requests")
    else:
        failures.append(f"unknown scenario {name}")
    return failures


def main() -> int:
    global PORT
    if not BINARY.exists():
        print(
            f"missing binary {BINARY}; run `cargo build --locked --bin codape` first",
            file=sys.stderr,
        )
        return 2
    server = Server(("127.0.0.1", 0), Handler)
    PORT = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    scenarios = [
        ("normal", "normal", "hello", {}),
        ("elicitation_eof", "elicitation_eof", "ask a question", {}),
        ("sigterm_mid_turn", "sigterm_slow", "slow answer", {"terminate_after": 3, "timeout": 20}),
        ("drop_mid_stream", "drop_mid_stream", "hello", {}),
        ("malformed_sse", "malformed_sse", "hello", {}),
        ("empty_200", "empty_200", "hello", {}),
        ("retry_429", "retry_429", "hello", {"timeout": 60}),
        ("in_flight_402", "in_flight_402", "hello", {"timeout": 60}),
        ("drop_rst", "drop_rst", "hello", {}),
        ("drop_chunked", "drop_chunked", "hello", {}),
        ("max_tokens_stop", "max_tokens_stop", "hello", {}),
        ("big_tool_output", "big_tool_output", "hello", {"timeout": 60}),
        (
            "outage_retry_bounded",
            "outage_retry_bounded",
            "hello",
            {
                "timeout": 90,
                "env_extra": {
                    "CODAPE_OUTAGE_RETRIES": "1",
                    "CODAPE_OUTAGE_RETRY_BASE_MS": "10",
                    "CODAPE_OUTAGE_RETRY_CEILING_MS": "20",
                },
            },
        ),
    ]
    selected = sys.argv[1:]
    failed = 0
    for name, mode, prompt, kwargs in scenarios:
        if selected and name not in selected:
            continue
        summary = run_scenario(name, mode, prompt, **kwargs)
        problems = expected_failures(name, summary)
        if problems:
            failed += 1
            summary["problems"] = problems
        print(json.dumps(summary), flush=True)
    server.shutdown()
    if failed:
        print(f"{failed} scenario(s) failed", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
