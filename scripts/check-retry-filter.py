#!/usr/bin/env python3
"""Check `scripts/retry-filter.jq` against a table of job lists.

The retry workflow's whole judgement rests on one selector, and the failure mode of
a wrong selector is silence: no jobs listed, "nothing to retry", and a branch that
stays red forever. `main` hit exactly that when a cancelled `Test (macOS plist
carrier)` did not match a filter written as `.name=="Test"`, so the filter now lives
in its own file and this script is what stops it rotting again.

Every case below is one of the two ways a filter breaks: too narrow (the incident,
cases 1-3) or too wide (retrying a genuinely red job, or claiming a successful run
had work to do).
"""
from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FILTER = ROOT / "scripts" / "retry-filter.jq"

# Each case: (name, jobs, ids the filter must select)
CASES: list[tuple[str, list[dict], list[int]]] = [
    (
        "the incident: a cancelled parameterised test job is selected",
        [
            {"id": 1, "name": "Test", "conclusion": "success"},
            {"id": 2, "name": "Test (macOS plist carrier)", "conclusion": "cancelled"},
            {"id": 3, "name": "Coverage", "conclusion": "success"},
        ],
        [2],
    ),
    (
        "a cancelled job of any name is infrastructure",
        [
            {"id": 4, "name": "SDK (Python)", "conclusion": "cancelled"},
            {"id": 5, "name": "Clippy", "conclusion": "cancelled"},
            {"id": 6, "name": "Docs", "conclusion": "success"},
        ],
        [4, 5],
    ),
    (
        "the plain names still match, as they did before",
        [
            {"id": 7, "name": "Test", "conclusion": "failure"},
            {"id": 8, "name": "Coverage", "conclusion": "failure"},
        ],
        [7, 8],
    ),
    (
        "the other parameterised test job matches",
        [{"id": 9, "name": "Test (Windows runtime)", "conclusion": "failure"}],
        [9],
    ),
    (
        "a name that only starts with `Test` is not a test job",
        [{"id": 10, "name": "Testflight Upload", "conclusion": "failure"}],
        [],
    ),
    (
        "a failed non-test job is left for a human",
        [
            {"id": 11, "name": "SDK (TypeScript)", "conclusion": "failure"},
            {"id": 12, "name": "Format", "conclusion": "failure"},
        ],
        [],
    ),
    (
        "a green run yields nothing to retry",
        [
            {"id": 13, "name": "Test", "conclusion": "success"},
            {"id": 14, "name": "Test (macOS plist carrier)", "conclusion": "success"},
            {"id": 15, "name": "Coverage", "conclusion": "skipped"},
        ],
        [],
    ),
    (
        "a still-running job is not selected on its way past",
        [{"id": 16, "name": "Test", "conclusion": None}],
        [],
    ),
]


def main() -> int:
    if not FILTER.exists():
        sys.exit(f"{FILTER} is missing; the retry workflow reads its filter from here")
    failures = 0
    for name, jobs, expected in CASES:
        result = subprocess.run(
            ["jq", "-r", "-f", str(FILTER)],
            input=json.dumps({"jobs": jobs}),
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode != 0:
            sys.exit(f"jq failed on {FILTER.name}: {result.stderr.strip()}")
        got = sorted({int(line.split()[0]) for line in result.stdout.splitlines() if line.strip()})
        if got != sorted(expected):
            failures += 1
            print(f"FAIL {name}: selected {got}, expected {sorted(expected)}")
        else:
            print(f"ok   {name}")
    if failures:
        sys.exit(f"{failures} case(s) wrong; fix {FILTER.name} or this table")
    print(f"{len(CASES)} cases pass.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
