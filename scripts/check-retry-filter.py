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
WORKFLOW = ROOT / ".github" / "workflows" / "retry-cancelled.yml"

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
    check_workflow_reads_filter()
    return 0


def check_workflow_reads_filter() -> None:
    """The retry step reads `scripts/retry-filter.jq` from the workspace.

    `workflow_run` runs the default branch's workflow file, but the job's
    workspace is empty unless it checks the repository out. Without the
    checkout the `cat` fails, the selector is empty, and the retry silently
    does nothing — which is how #254's cancelled macOS job went un-retried. A
    selector that is tested but never read is the same silent failure the
    filter file was introduced to stop.
    """
    text = WORKFLOW.read_text(encoding="utf-8")
    use = "cat scripts/retry-filter.jq"
    use_at = text.find(use)
    if use_at == -1:
        sys.exit(f"{WORKFLOW.name} no longer reads {use.removeprefix('cat ')!r}; update this check")
    checkout_at = text.find("uses: actions/checkout")
    if checkout_at == -1:
        sys.exit(
            f"{WORKFLOW.name} never checks the repository out, so {use!r} cannot find the selector"
        )
    if checkout_at > use_at:
        sys.exit(f"{WORKFLOW.name} checks out the repository only after {use!r}")
    # `/actions/runs/{id}/jobs` returns 30 jobs per page by default and the CI
    # matrix is 40 jobs; the cancelled job sat on page 2 and the retry reported
    # "nothing to retry" (run 51232132309). The selector must see every page.
    jobs_at = text.find("actions/runs/$RUN_ID/jobs")
    if jobs_at == -1:
        sys.exit(f"{WORKFLOW.name} no longer lists the run's jobs; update this check")
    call_start = text.rfind("gh api", 0, jobs_at)
    jobs_call = text[call_start : jobs_at + 60]
    if "--paginate" not in jobs_call and "per_page=100" not in jobs_call:
        sys.exit(
            f"{WORKFLOW.name} lists jobs without pagination; a job past the first 30 is invisible"
        )
    # A job cancelled before a runner acquired it has no log (the logs
    # endpoint 404s); the retry must fall back to the job's own conclusion
    # instead of treating it as unreadable.
    if "job state without a log" not in text or ".conclusion // .status" not in text:
        sys.exit(
            f"{WORKFLOW.name} gives up on a job with no log instead of reading its conclusion; "
            "a runner-cancelled job would never be retried"
        )
    print("ok   workflow checks out the repository before reading the selector")
    print("ok   workflow paginates the jobs listing")
    print("ok   workflow classifies a log-less cancelled job from its conclusion")


if __name__ == "__main__":
    raise SystemExit(main())
