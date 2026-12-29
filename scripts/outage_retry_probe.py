#!/usr/bin/env python3
"""Manually verify a real provider-outage 429 storm against the binary.

The mock provider answers every request with `429 Upstream model provider is
temporarily unavailable` until `--outage-seconds` have passed, then answers
normally. This is the long-running companion to `headless_stress.py`: it is
too slow for CI, but it proves that the default outage-retry allowance rides
out a multi-minute storm and still terminates a longer one as
`ApiUnavailable` instead of hanging forever.

Examples:
  # 5-minute storm: the default allowance (~18 min incl. request retries)
  # survives and the run completes.
  python3 scripts/outage_retry_probe.py --outage-seconds 300 --expect survive
  # 21-minute storm: the run ends cleanly with the provider-unavailable error
  # before the storm lifts.
  python3 scripts/outage_retry_probe.py --outage-seconds 1260 --expect end
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import shutil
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
STATE = {"started": 0.0, "outage_seconds": 0.0, "count": 0, "lock": threading.Lock()}
PORT = 0


def sse_text(text: str) -> str:
    escaped = json.dumps(text)
    return (
        "event: content_block_start\n"
        'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
        "event: content_block_delta\n"
        f'data: {{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{escaped}}}}}\n\n'
        "event: content_block_stop\n"
        'data: {"type":"content_block_stop","index":0}\n\n'
        "event: message_delta\n"
        'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":10,"output_tokens":20}}\n\n'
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


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *args: object) -> None:
        pass

    def do_POST(self) -> None:  # noqa: N802 - stdlib handler name
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode("utf-8", "replace")
        del body
        with STATE["lock"]:
            STATE["count"] += 1
            n = STATE["count"]
        # The engine only spends outage retries on a session that holds work
        # (`session_holds_work`): a lone prompt can be re-run for free. So the
        # first request succeeds with a Bash tool call; the outage starts on
        # the follow-up request, once an assistant turn and tool result exist.
        if n == 1:
            sse = sse_tool(
                "tool_outage_probe",
                "Bash",
                {"command": "echo outage-probe"},
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(sse)
            self.wfile.flush()
            return
        elapsed = time.time() - STATE["started"]
        if elapsed < STATE["outage_seconds"]:
            raw = json.dumps(
                {
                    "type": "error",
                    "error": {
                        "type": "rate_limit_error",
                        "message": "Upstream model provider is temporarily unavailable. Please try again in a moment.",
                    },
                }
            ).encode()
            self.send_response(429)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
            self.wfile.flush()
            return
        sse = sse_text("SURVIVED OK done.").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(sse)
        self.wfile.flush()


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


def main() -> int:
    global PORT
    parser = argparse.ArgumentParser()
    parser.add_argument("--outage-seconds", type=float, required=True)
    parser.add_argument("--timeout", type=float, default=1800, help="hard wall timeout")
    parser.add_argument("--expect", choices=("survive", "end"), required=True)
    args = parser.parse_args()

    if not BINARY.exists():
        print(f"missing binary {BINARY}", file=sys.stderr)
        return 2
    server = Server(("127.0.0.1", 0), Handler)
    PORT = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()

    STATE["outage_seconds"] = args.outage_seconds
    tmp = tempfile.mkdtemp(prefix="codape-outage-")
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
    STATE["started"] = time.time()
    proc = subprocess.Popen(
        [
            str(BINARY),
            "-p",
            "--output-format",
            "stream-json",
            "--dangerously-skip-permissions",
            "--no-session-persistence",
            "--no-telemetry",
            "hello",
        ],
        cwd=tmp,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    timed_out = False
    try:
        out, err = proc.communicate(timeout=args.timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        proc.kill()
        out, err = proc.communicate()
    elapsed = round(time.time() - STATE["started"], 1)
    frames = parse_frames(out)
    results = [frame for frame in frames if frame.get("type") == "result"]
    last = results[-1] if results else None
    summary = {
        "outage_s": args.outage_seconds,
        "expect": args.expect,
        "elapsed_s": elapsed,
        "rc": proc.returncode,
        "timed_out": timed_out,
        "requests": STATE["count"],
        "result": None
        if last is None
        else {
            "subtype": last.get("subtype"),
            "is_error": last.get("is_error"),
            "num_turns": last.get("num_turns"),
            "error": (last.get("error") or "")[:200],
            "result": (last.get("result") or "")[:200],
        },
        "stderr_tail": err.strip()[-200:],
    }
    print(json.dumps(summary, indent=2), flush=True)
    shutil.rmtree(tmp, ignore_errors=True)
    server.shutdown()

    if timed_out:
        print("FAIL: process hung past the hard timeout", file=sys.stderr)
        return 1
    result = summary["result"]
    if result is None:
        print("FAIL: no result frame", file=sys.stderr)
        return 1
    if args.expect == "survive":
        ok = (
            not result["is_error"]
            and result["subtype"] == "success"
            and "SURVIVED" in (result["result"] or "")
        )
        if not ok:
            print(f"FAIL: expected the run to survive the outage: {result}", file=sys.stderr)
            return 1
        print(f"PASS: survived a {args.outage_seconds:.0f}s outage in {elapsed}s")
        return 0
    # expect end
    error_text = ((result.get("error") or "") + " " + (result.get("result") or "")).lower()
    ok = bool(result["is_error"]) and (
        "unavailable" in error_text or result["subtype"] == "error_during_execution"
    )
    if not ok:
        print(f"FAIL: expected a clean provider-unavailable ending: {result}", file=sys.stderr)
        return 1
    print(f"PASS: ended after {elapsed}s on a {args.outage_seconds:.0f}s outage as {result['subtype']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
