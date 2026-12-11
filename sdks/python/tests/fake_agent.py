"""A stand-in for `codape`, replaying the shared conformance vectors.

The vectors live at `sdks/conformance/stream-json-v1.json` — the same file the
TypeScript fixture replays, so the reader rules are one claim tested twice rather
than two that can drift apart. The file is deliberately hostile in the ways the
protocol allows: a non-JSON line, a JSON array, an object with no `type`, a frame
kind from a later version, and two `result` frames for one turn. Each line the host
writes is echoed back so a test can assert on what the wrapper produced.
"""

import json
import sys
from pathlib import Path

VECTOR_PATH = Path(__file__).resolve().parents[2] / "conformance" / "stream-json-v1.json"


def send(value: object) -> None:
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()


def main() -> None:
    path = Path(sys.argv[1]) if len(sys.argv) > 1 else VECTOR_PATH
    vectors = json.loads(path.read_text(encoding="utf-8"))
    opening = [entry for entry in vectors["outbound"] if entry.get("when", "open") == "open"]
    closing = [entry for entry in vectors["outbound"] if entry.get("when") == "after-writes"]
    expected = len(vectors["host_writes"])

    for entry in opening:
        send(entry.get("raw", entry))

    seen = 0
    for line in sys.stdin:
        send({"type": "system", "subtype": "host_line", "line": line.strip()})
        seen += 1
        if seen == expected:
            # The writer promises one result per turn; the duplicate is the case
            # a reader has to absorb.
            for entry in closing:
                send(entry.get("raw", entry))
            return


if __name__ == "__main__":
    main()
