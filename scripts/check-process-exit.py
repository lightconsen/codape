#!/usr/bin/env python3
"""Keep `process::exit` out of library code.

`std::process::exit` skips destructors: buffered telemetry and transcript
writers never flush, in-flight artifact cleanup never runs, and a plugin
monitor left holding a TUI dies with the terminal in raw mode. The CLI's
own entry points and the two signal handlers may use it — they are the
process's last act and everything else must go through normal returns and
the session teardown path.

This check scans non-test Rust code for `process::exit` / `process::abort`
calls. The few sites that are allowed are listed in
`scripts/process_exit_allowlist.txt` with the reason. A new hit without a
line there fails the build; a stale line for code that no longer exists
fails it too, the same discipline as scripts/check-byte-slices.py.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ALLOWLIST = ROOT / "scripts" / "process_exit_allowlist.txt"

SPAWN = re.compile(r"process::(?:exit|abort)\(")

# Entry-point files: `main.rs` of every bin crate. A binary's last act may
# be exiting with a status; library code must return instead.
EXEMPT_FILES = {
    "crates/cli/src/main.rs",
    "crates/plugins/src/bin/codape-wasm-compile.rs",
    "crates/cli/src/bin/llm_cassette.rs",
}

HEADER = "# `process::exit` calls allowed in production code (see check-process-exit.py)."


def production_lines(path: Path) -> list[tuple[int, str]]:
    """Lines before the first `#[cfg(test)]`, which is where this workspace
    keeps its test modules. Code after that line is test code and exempt.

    A module's tests may also live in a file beside it — `<module>/tests.rs`,
    the layout CONTRIBUTING.md prescribes — where the `#[cfg(test)]` marker
    sits in the parent that declares the module rather than in the file
    itself. Such a file is test code entire, as is anything under a `tests/`
    directory."""
    if path.name == "tests.rs" or "/tests/" in f"/{path.as_posix()}":
        return []
    out: list[tuple[int, str]] = []
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if line.lstrip().startswith("#[cfg(test)]"):
            break
        out.append((number, line))
    return out


def scan() -> dict[str, list[int]]:
    hits: dict[str, list[int]] = {}
    for path in sorted((ROOT / "crates").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        if rel in EXEMPT_FILES:
            continue
        for number, line in production_lines(path):
            if SPAWN.search(line) and not line.lstrip().startswith("//"):
                hits.setdefault(rel, []).append(number)
    return hits


def load_allowlist() -> dict[str, str]:
    entries: dict[str, str] = {}
    if not ALLOWLIST.exists():
        return entries
    for line in ALLOWLIST.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        path, _, reason = line.partition(" ")
        entries[path] = reason.strip()
    return entries


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--update", action="store_true", help="rewrite the allowlist from the tree"
    )
    args = parser.parse_args()

    hits = scan()

    if args.update:
        lines = [HEADER]
        for path in hits:
            lines.append(f"{path} TODO: why exiting here skips no teardown the run owes")
        ALLOWLIST.write_text("\n".join(lines) + "\n", encoding="utf-8")
        print(f"wrote {len(hits)} entr{'y' if len(hits) == 1 else 'ies'} to {ALLOWLIST}")
        return 0

    allowed = load_allowlist()
    failures = 0

    for path, lines in hits.items():
        if path not in allowed:
            for number in lines:
                print(f"{path}:{number}: process::exit; return an error instead")
                failures += 1

    for path in allowed:
        if path not in hits:
            print(f"{path}: allowlist entry has no matching exit; remove the stale line")
            failures += 1

    if failures:
        print(f"\n{failures} problem(s); see the header of this script for the rule")
        return 1
    print("process-exit check passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
