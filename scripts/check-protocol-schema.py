#!/usr/bin/env python3
"""Fail when the committed protocol schema has drifted from the code.

`schemas/protocol-v1.json` is the machine-readable contract hosts parse
(see docs/agent-protocol.md). It is generated, never hand-edited:

    cargo run -p codape-events --bin codape-events-schema > schemas/protocol-v1.json

This check regenerates it and compares byte for byte, so a change to a wire
type that did not regenerate and review the schema fails here. Review the
regenerated diff: additive frame fields are fine for v1; anything that
removes or retypes a field a tolerant reader cannot skip is a protocol
version bump.
"""
import subprocess
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent
committed = root / "schemas" / "protocol-v1.json"

generated = subprocess.run(
    ["cargo", "run", "--quiet", "-p", "codape-events", "--bin", "codape-events-schema"],
    capture_output=True,
    text=True,
    cwd=root,
    check=False,
)
if generated.returncode != 0:
    sys.exit(f"schema generation failed:\n{generated.stderr}")

if not committed.exists():
    sys.exit(f"{committed} is missing; regenerate it (see this script's docstring)")

if generated.stdout != committed.read_text():
    sys.exit(
        f"{committed} is stale. Regenerate with:\n"
        "  cargo run -p codape-events --bin codape-events-schema > schemas/protocol-v1.json"
    )
print(f"{committed.name} matches the code.")
