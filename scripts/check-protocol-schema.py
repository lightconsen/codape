#!/usr/bin/env python3
"""Fail when a committed protocol schema has drifted from the code.

Two wire contracts are generated here and committed, never hand-edited:

    cargo run -p codape-events --bin codape-events-schema > schemas/protocol-v1.json
    cargo run -p codape-server --bin codape-daemon-schema > schemas/daemon-ws-v1.json

`schemas/protocol-v1.json` is the stream-json contract a host parses (see
docs/agent-protocol.md); `schemas/daemon-ws-v1.json` is the daemon WebSocket
contract (see docs/server-protocol.md). This check regenerates both and compares
byte for byte, so a change to a wire type that did not regenerate and review the
schema fails here. Review the regenerated diff: additive frame fields are fine
for a version; anything that removes or retypes a field a tolerant reader cannot
skip is a protocol version bump.
"""
import subprocess
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent

SCHEMAS = [
    ("codape-events", "codape-events-schema", "protocol-v1.json"),
    ("codape-server", "codape-daemon-schema", "daemon-ws-v1.json"),
]

for package, bin_name, file_name in SCHEMAS:
    committed = root / "schemas" / file_name
    regenerate = f"cargo run -p {package} --bin {bin_name} > schemas/{file_name}"

    generated = subprocess.run(
        ["cargo", "run", "--quiet", "-p", package, "--bin", bin_name],
        capture_output=True,
        text=True,
        cwd=root,
        check=False,
    )
    if generated.returncode != 0:
        sys.exit(f"schema generation failed:\n{generated.stderr}")

    if not committed.exists():
        sys.exit(f"{committed} is missing; regenerate it with:\n  {regenerate}")

    if generated.stdout != committed.read_text():
        sys.exit(f"{committed} is stale. Regenerate with:\n  {regenerate}")
    print(f"{committed.name} matches the code.")
