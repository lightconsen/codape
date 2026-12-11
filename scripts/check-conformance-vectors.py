#!/usr/bin/env python3
"""Check the SDK conformance vectors against the schema they claim to describe.

`sdks/conformance/stream-json-v1.json` is the shared fixture both SDK suites (and,
ideally, any third-party host) drive their reader against. It is data, so it can be
wrong in a way no test notices: a typo'd frame kind, an answer to a request id that
was never asked, or an `expect` block that quietly matches a broken fake instead of
the protocol. This script re-derives what a correct reader must do — independently of
either SDK — and refuses the file when the two disagree.

Three checks, each catching a distinct way the fixture could rot:

1. **Vocabulary.** Every frame kind in the vectors must exist in
   `schemas/protocol-v1.json`'s root union. If the protocol grows a kind, the fixture
   has to be reviewed rather than silently left behind.
2. **Reference integrity.** Every `control_response` answers a `request_id` that a
   `control_request` actually emitted; every `mod_action` names a button id that
   actually appears in an element tree. A vector that presses an invented button tests
   nothing and passes forever.
3. **The reader rules, re-implemented.** Skip non-JSON, non-objects, objects with no
   `type`, and unknown kinds; collapse the duplicate `result` to one. The recomputed
   sequence must equal `expect.yielded_types` — the fixture cannot both claim a rule
   and depend on a reader that breaks it.
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VECTORS = ROOT / "sdks" / "conformance" / "stream-json-v1.json"
SCHEMA = ROOT / "schemas" / "protocol-v1.json"

# `raw` is how a vector spells a line that is not a frame; it never reaches a reader.
WRAPPERS = {"raw"}


def schema_frame_kinds() -> set[str]:
    schema = json.loads(SCHEMA.read_text())
    kinds = set()
    for arm in schema.get("oneOf", []) + schema.get("anyOf", []):
        const = (arm.get("properties") or {}).get("type", {}).get("const")
        if isinstance(const, str):
            kinds.add(const)
    if not kinds:
        sys.exit(f"no frame kinds found in {SCHEMA}; the schema changed shape")
    return kinds


def element_ids(node) -> set[str]:
    """Every button id in an element tree, however deeply nested."""
    found = set()
    if isinstance(node, dict):
        if node.get("type") == "button" and isinstance(node.get("id"), str):
            found.add(node["id"])
        for key in ("elements", "children", "updates"):
            found |= element_ids(node.get(key))
    elif isinstance(node, list):
        for item in node:
            found |= element_ids(item)
    return found


def read_as_a_tolerant_reader(outbound: list[dict]) -> list[str]:
    """The documented reader rules, applied independently of both SDKs."""
    known = schema_frame_kinds()
    yielded: list[str] = []
    saw_result = False
    for entry in outbound:
        if "raw" in entry:
            line = entry["raw"]
            try:
                value = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(value, dict):
                continue
            kind = value.get("type")
            if not isinstance(kind, str):
                continue
        else:
            kind = entry.get("type")
        if not isinstance(kind, str) or kind not in known:
            continue
        if kind == "result":
            if saw_result:
                continue
            saw_result = True
        yielded.append(kind)
    return yielded


def main() -> int:
    if not VECTORS.exists():
        sys.exit(f"{VECTORS} is missing")
    vectors = json.loads(VECTORS.read_text())
    errors: list[str] = []

    outbound = vectors.get("outbound") or []
    writes = vectors.get("host_writes") or []
    expect = vectors.get("expect") or {}
    known = schema_frame_kinds()

    if not outbound or not writes or not expect:
        errors.append("outbound, host_writes and expect are all required")

    # 1. vocabulary
    for index, entry in enumerate(outbound):
        kind = entry.get("type")
        if kind is None and "raw" not in entry:
            errors.append(f"outbound[{index}] has neither a type nor a raw line")
        if isinstance(kind, str) and kind not in known:
            errors.append(f"outbound[{index}] uses {kind!r}, absent from the schema's root union")
    for index, write in enumerate(writes):
        kind = write.get("type")
        if kind not in known:
            errors.append(f"host_writes[{index}] uses {kind!r}, absent from the schema")

    # 2. reference integrity
    asked = {
        entry["request_id"]
        for entry in outbound
        if entry.get("type") == "control_request" and isinstance(entry.get("request_id"), str)
    }
    buttons = {bid for entry in outbound for bid in element_ids(entry)}
    for index, write in enumerate(writes):
        if write.get("type") == "control_response":
            request_id = (write.get("response") or {}).get("request_id")
            if request_id not in asked:
                errors.append(
                    f"host_writes[{index}] answers {request_id!r}, which no control_request asked"
                )
        if write.get("type") == "mod_action":
            pressed = write.get("id")
            if pressed not in buttons:
                errors.append(
                    f"host_writes[{index}] presses {pressed!r}, which no element tree contains"
                )
    for index, entry in enumerate(outbound):
        if entry.get("type") == "control_request":
            subtype = (entry.get("request") or {}).get("subtype")
            if subtype not in {"can_use_tool", "elicitation"}:
                errors.append(f"outbound[{index}] has an unknown control subtype {subtype!r}")

    # 3. the reader rules
    recomputed = read_as_a_tolerant_reader(outbound)
    claimed = expect.get("yielded_types") or []
    if recomputed != claimed:
        errors.append(f"expect.yielded_types is wrong: the rules yield {recomputed}")
    results = sum(1 for kind in claimed if kind == "result")
    if results != expect.get("result_count", results):
        errors.append(f"result_count {expect.get('result_count')} disagrees with {results}")
    duplicates = [e for e in outbound if e.get("type") == "result"]
    if len(duplicates) > 1 and results != 1:
        errors.append("a duplicate result is present but was not absorbed")

    if errors:
        print(f"{VECTORS.name}: {len(errors)} problem(s)", file=sys.stderr)
        for error in errors:
            print(f"  - {error}", file=sys.stderr)
        return 1
    print(
        f"{VECTORS.name}: {len(outbound)} outbound lines, {len(writes)} expected host writes, "
        f"{len(claimed)} yielded frames."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
