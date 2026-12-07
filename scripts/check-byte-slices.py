#!/usr/bin/env python3
"""Keep `&text[..N]` byte-index slicing out of production code.

`String::truncate` and `&s[..n]` panic when `n` is not a UTF-8 character
boundary, and the release profile sets `panic = "abort"`, so a single CJK
character straddling the limit kills the whole process. The safe truncation
helpers live in `codape_core::text_utils`; display code must use them.

This check scans non-test Rust code for byte-index slicing with a constant
bound (`&x[..123]`, `&x[..SOME_CONST]`, `x.truncate(123)`). Slicing with a
computed index (a `find()` result, a parsed offset) is fine — those are
character boundaries by construction — so only constant bounds are flagged.

The few sites that slice at a constant offset with a proof the index is a
boundary (e.g. stripping a fixed-width ASCII prefix) are listed in
`scripts/byte_slice_allowlist.txt` with the reason. A new hit without a line
there fails the build; a stale line for code that no longer exists fails it
too, the same discipline as scripts/check-unsafe.py.

Usage: scripts/check-byte-slices.py [--update]
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ALLOWLIST = ROOT / "scripts" / "byte_slice_allowlist.txt"

# `&name[..123]` / `&name[..CONST]` / `name.truncate(123)` — constant bounds
# only. A variable or call result as the bound is a computed index and is not
# what this check exists to catch.
SLICE = re.compile(
    r"&[A-Za-z_][A-Za-z0-9_.]*\[\.\.(?:[0-9_]+|[A-Z][A-Z0-9_]+)\]"
    r"|[A-Za-z_][A-Za-z0-9_.]*\.truncate\([0-9_]+\)"
)

HEADER = "# Constant-bound byte slices allowed in production code (see check-byte-slices.py)."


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
        for number, line in production_lines(path):
            if SLICE.search(line) and not line.lstrip().startswith("//"):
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
    parser.add_argument("--update", action="store_true", help="rewrite the allowlist from the tree")
    args = parser.parse_args()

    hits = scan()

    if args.update:
        lines = [HEADER]
        for path in hits:
            lines.append(f"{path} TODO: why the constant bound is provably a character boundary")
        ALLOWLIST.write_text("\n".join(lines) + "\n", encoding="utf-8")
        print(f"wrote {len(hits)} entr{'y' if len(hits) == 1 else 'ies'} to {ALLOWLIST}")
        return 0

    allowed = load_allowlist()
    failures = 0

    for path, lines in hits.items():
        if path not in allowed:
            for number in lines:
                print(f"{path}:{number}: constant-bound byte slice; use codape_core::text_utils")
                failures += 1

    for path in allowed:
        if path not in hits:
            print(f"{path}: allowlist entry has no matching slice; remove the stale line")
            failures += 1

    if failures:
        print(f"\n{failures} problem(s); see the header of this script for the rule")
        return 1
    print("byte-slice check passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
