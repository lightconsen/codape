"""A stand-in for `codape`, used by the SDK's own tests.

It speaks the frame shapes and echoes back every line its host writes, so a test
can assert on what the wrapper produced without a Rust binary in the loop. It is
deliberately hostile in the ways the protocol allows: a non-JSON line, a JSON
array, an object with no `type`, a frame kind from a later version, and two
`result` frames for one turn. Those are the reader rules
(docs/agent-protocol.md) the wrapper promises to survive, and a wrapper is where
they actually bite.
"""

import json
import sys

FRAMES = [
    {
        "type": "system",
        "subtype": "init",
        "session_id": "sess_fake",
        "protocol_version": 1,
        "model": "fake",
        "capabilities": {"can_use_tool": True, "elicitation": True, "mod_ui": True},
    },
    "this line is not json at all",
    [1, 2, 3],
    {"unparseable_object_without_type": True},
    {"type": "from_a_future_version", "note": "unknown kinds are skipped"},
    {
        "type": "assistant",
        "session_id": "sess_fake",
        "message": {"role": "assistant", "content": [{"type": "text", "text": "working"}]},
    },
    {
        "type": "control_request",
        "request_id": "r1",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "bash",
            "input": {"command": "ls"},
            "reason": "needs approval",
            "allow_session": True,
        },
    },
    {
        "type": "control_request",
        "request_id": "e1",
        "request": {
            "subtype": "elicitation",
            "questions": [
                {
                    "question": "Which?",
                    "header": "q",
                    "options": [{"label": "A", "description": ""}],
                    "multi_select": False,
                }
            ],
        },
    },
    {
        "type": "system",
        "subtype": "mod_ui",
        "session_id": "sess_fake",
        "elements": [{"type": "button", "label": "Go", "id": "go"}],
    },
]


def send(value: object) -> None:
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()


def main() -> None:
    for frame in FRAMES:
        send(frame)
    seen = 0
    for line in sys.stdin:
        send({"type": "system", "subtype": "host_line", "session_id": "sess_fake", "line": line.strip()})
        seen += 1
        if seen == 3:
            # The writer promises one result per turn; the duplicate is the case a
            # reader has to absorb.
            send({"type": "result", "subtype": "success", "is_error": False, "duration_ms": 1,
                  "num_turns": 1, "session_id": "sess_fake", "result": "done"})
            send({"type": "result", "subtype": "success", "is_error": False, "duration_ms": 1,
                  "num_turns": 1, "session_id": "sess_fake", "result": "again"})
            return


if __name__ == "__main__":
    main()
