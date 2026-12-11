#!/usr/bin/env python3
"""Decide whether a pull request is documentation-only, and check the docs' links.

Two modes, both used by `.github/workflows/ci.yml`:

    classify --names FILE [--nul]   read changed paths, write GITHUB_OUTPUT lines
    check-links [ROOT ...]          verify every relative markdown link and anchor
    selftest                        assert both of the above on synthetic input

Why classify lives in a script rather than in workflow shell: the whole point of
this gate is to be wrong *loudly*. A docs PR that silently skips the test matrix
is a PR whose docs can have renamed a bundled skill's behaviour out from under a
test, and the only defence is the exactness of the path rules below — which are
worth more than an inline `grep` nobody tests. The rules are:

* `docs_only` requires every changed path to be inert documentation.
* `crates/core/bundled-skills/**` is excluded from "inert": those markdown files
  are compiled into the binary (`include_str!` in `crates/core/src/bundled_skills.rs`),
  so a change there is a behaviour change wearing a `.md` extension.
* `.rs` files are never inert regardless of content: their doc comments are the
  source of JSON-schema descriptions (see `scripts/check-protocol-schema.py`),
  which is discovered the expensive way when this is forgotten.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

# Extensions that are inert wherever they live. Markdown is the documentation;
# the images exist only inside docs/ pages today, but listing them keeps the
# rule "changed bytes cannot alter behaviour" true even if a figure is added.
INERT_SUFFIXES = (".md", ".png", ".jpg", ".jpeg", ".gif", ".svg")

# Markdown that is compiled into the binary. A change here must run the tests.
COMPILED_IN_MARKDOWN = "crates/core/bundled-skills/"

# Flat objects of name to value, appended to $GITHUB_OUTPUT by the caller.
def classify(paths: list[str]) -> dict[str, str]:
    """Whether every path is inert documentation, and whether any docs moved."""
    docs_changed = False
    docs_only = bool(paths)
    for path in paths:
        normalised = path.replace("\\", "/")
        is_inert = normalised.endswith(INERT_SUFFIXES)
        if is_inert:
            docs_changed = True
        if not is_inert or normalised.startswith(COMPILED_IN_MARKDOWN):
            docs_only = False
    return {"docs_only": str(docs_only).lower(), "docs_changed": str(docs_changed).lower()}


# --- link checking ------------------------------------------------------------

# A markdown link: inline `[text](target)`. The target may carry a `"title"`;
# angle-bracket form `<...>` is inside the capture and stripped later.
LINK = re.compile(r"\[[^\]]*\]\(([^)]*)\)")
# ATX headings only; setext (`---` under text) is not used in this repository's
# docs and would need context this line scan does not have.
HEADING = re.compile(r"^#{1,6}\s+(.*)$")
FENCE = re.compile(r"^\s*(```|~~~)")
# Everything a GitHub anchor discards: characters that are not letters, digits,
# spaces, hyphens or underscores (Unicode-aware, so CJK prose keeps its words).
NON_SLUG = re.compile(r"[^\w\- ]+", re.UNICODE)
INLINE_CODE = re.compile(r"`([^`]*)`")
LINK_SYNTAX = re.compile(r"\[([^\]]*)\]\([^)]*\)")
# Explicit anchors: GitHub resolves a fragment against any element `id` (and the
# legacy `name`), not just headings — the long-defect lists in the benchmark
# ledgers name their entries this way.
EXPLICIT_ID = re.compile(r"\b(?:id|name)=\"([^\"]+)\"")
# Only asterisks: GitHub treats an underscore inside a word (`mod_ui`) as a
# literal character, and `_emphasis_` in a heading does not appear in this
# repository's docs — stripping both would mis-slug every code identifier.
EMPHASIS = re.compile(r"\*+")


def heading_slug(text: str) -> str:
    """GitHub's anchor for a heading: format stripped, lowercased, spaces to hyphens."""
    text = INLINE_CODE.sub(r"\1", text)
    text = LINK_SYNTAX.sub(r"\1", text)
    text = EMPHASIS.sub("", text)
    text = NON_SLUG.sub("", text).strip().lower()
    return text.replace(" ", "-")


def clean_target(raw: str) -> str:
    target = raw.strip()
    if target.startswith("<") and target.endswith(">"):
        target = target[1:-1]
    # `"title"` / `(title)` suffix separated by whitespace outside any space in
    # the path: a link to `a b.md` with a title is rare, a title is common.
    match = re.match(r'^(\S+)\s+["(].*[")]$', target)
    if match:
        target = match.group(1)
    return target


def is_external(target: str) -> bool:
    return (
        target == ""
        or "://" in target
        or target.startswith("mailto:")
        or target.startswith("#")  # same-file anchor; checked against its own file
    )


class LinkReport:
    def __init__(self) -> None:
        self.broken: list[str] = []
        self.files = 0
        self.links = 0

    def say(self, where: str, detail: str) -> None:
        self.broken.append(f"{where}: {detail}")


def collect_anchors(md_files: list[Path]) -> dict[Path, set[str]]:
    anchors: dict[Path, set[str]] = {}
    for path in md_files:
        slugs: set[str] = set()
        in_fence = False
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            if FENCE.match(line):
                in_fence = not in_fence
                continue
            if in_fence:
                continue
            for explicit in EXPLICIT_ID.findall(line):
                slugs.add(explicit)
            heading = HEADING.match(line)
            if heading:
                # GitHub numbers duplicate anchors (`#x`, `#x-1`); a link to the
                # second section named "Setup" targets `setup-1`. Accept any
                # `slug(-<n>)?` for a present slug — the numbering order needs
                # document context this scan keeps anyway via the base slug.
                base = heading_slug(heading.group(1))
                slugs.add(base)
                for suffix in range(1, 10):
                    slugs.add(f"{base}-{suffix}")
        anchors[path] = slugs
    return anchors


def check_links(roots: list[Path]) -> LinkReport:
    report = LinkReport()
    md_files: list[Path] = []
    for root in roots:
        if root.is_file() and root.suffix == ".md":
            md_files.append(root.resolve())
            continue
        for path in sorted(root.rglob("*.md")) if root.is_dir() else []:
            if any(part.startswith(".") or part == "node_modules" for part in path.parts):
                continue
            # Resolve at collection time: a temp directory or a checkout path
            # can be a symlink (`/var` is on macOS), and the table keys must
            # match what link resolution computes below.
            md_files.append(path.resolve())
    anchors = collect_anchors(md_files)
    for path in md_files:
        report.files += 1
        in_fence = False
        for number, line in enumerate(
            path.read_text(encoding="utf-8", errors="replace").splitlines(), start=1
        ):
            if FENCE.match(line):
                in_fence = not in_fence
                continue
            if in_fence:
                continue
            for raw in LINK.findall(line):
                target = clean_target(raw)
                if target == "" or "://" in target or target.startswith("mailto:"):
                    continue
                report.links += 1
                where = f"{path}:{number}"
                if target.startswith("#"):
                    if target[1:] not in anchors[path]:
                        report.say(where, f"anchor {target} matches no heading in this file")
                    continue
                file_part, _, fragment = target.partition("#")
                # Percent-encoded spaces are how some editors write them.
                resolved = (path.parent / file_part.replace("%20", " ")).resolve()
                if not resolved.exists():
                    report.say(where, f"no such file: {target}")
                elif fragment and resolved.suffix == ".md":
                    if resolved not in anchors:
                        # A file outside the scanned roots: its anchors are not
                        # in the table; checking its existence is all we can say.
                        continue
                    if fragment not in anchors[resolved]:
                        report.say(where, f"anchor #{fragment} matches no heading in {file_part}")
    return report


# --- selftest -----------------------------------------------------------------

def selftest() -> int:
    # classify: inert docs only
    assert classify(["docs/a.md"])["docs_only"] == "true"
    assert classify(["README.md", "docs/b.md"])["docs_only"] == "true"
    assert classify(["docs/figure.png"])["docs_only"] == "true"
    # classify: anything behavioural clears the gate
    assert classify(["docs/a.md", "src/main.rs"])["docs_only"] == "false"
    assert classify([".github/workflows/ci.yml"])["docs_only"] == "false"
    assert classify(["Cargo.lock"])["docs_only"] == "false"
    # classify: the docs directory that is compiled into the binary
    assert classify(["crates/core/bundled-skills/commit/SKILL.md"])["docs_only"] == "false"
    assert classify(["crates/core/bundled-skills/commit/SKILL.md"])["docs_changed"] == "true"
    # classify: an empty change set is not "docs only" — nothing was proven
    assert classify([])["docs_only"] == "false"

    # heading_slug: parentheses dropped, hyphens inside words kept
    assert (
        heading_slug("Near-miss batch A2 and its Claude pair arms (2026-12-10)")
        == "near-miss-batch-a2-and-its-claude-pair-arms-2026-12-10"
    )
    # an em dash is dropped and both spaces survive: `a -- b` -> `a--b`
    assert heading_slug("Re-run — verdict") == "re-run--verdict"
    assert heading_slug("`serve --permissions` pins the mode") == "serve---permissions-pins-the-mode"
    assert heading_slug("What *the* handshake tells a surface") == "what-the-handshake-tells-a-surface"

    # clean_target: titles and angle brackets
    assert clean_target('a.md "the title"') == "a.md"
    assert clean_target("<a b.md>") == "a b.md"
    assert clean_target("plain.md") == "plain.md"

    # check-links: one good file, one broken path, one broken anchor
    import tempfile

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "target.md").write_text(
            "# Real Heading\n\nsee [ok](other.md) and [bad](missing.md)\n"
            "and [anchor ok](target.md#real-heading)\n"
            "and [anchor bad](target.md#nope)\n"
            "<a id=\"named-spot\"></a>\n"
            "and [html anchor](target.md#named-spot)\n",
            encoding="utf-8",
        )
        (root / "other.md").write_text("# Other\n", encoding="utf-8")
        (root / "fenced.md").write_text(
            "```\n[dont count](nowhere.md)\n```\n[do count](other.md)\n", encoding="utf-8"
        )
        report = check_links([root / "target.md", root / "other.md", root / "fenced.md"])
        details = "\n".join(report.broken)
        assert len(report.broken) == 2, f"expected exactly the two broken links:\n{details}"
        assert "missing.md" in details
        assert "#nope" in details
        assert "dont count" not in details
    print("selftest ok")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="mode", required=True)
    cls = sub.add_parser("classify")
    cls.add_argument("--names", required=True, type=Path, help="file of changed paths")
    cls.add_argument("--nul", action="store_true", help="paths are NUL-separated (git -z)")
    links = sub.add_parser("check-links")
    links.add_argument("roots", nargs="*", default=[Path("docs"), Path("README.md")])
    sub.add_parser("selftest")
    args = parser.parse_args(argv)

    if args.mode == "selftest":
        return selftest()
    if args.mode == "classify":
        try:
            blob = args.names.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            # Fail closed toward full CI: a scoper that cannot read its input
            # must not be the reason a behavioural PR skips its tests.
            print("docs_only=false")
            print(f"docs_changed=false")
            print(f"warning: cannot read {args.names}: {exc}", file=sys.stderr)
            return 0
        paths = [p for p in blob.split("\0" if args.nul else "\n") if p.strip()]
        for key, value in classify(paths).items():
            print(f"{key}={value}")
        return 0
    report = check_links([Path(r) for r in args.roots])
    print(f"checked {report.files} files, {report.links} relative links")
    for line in report.broken:
        print(line, file=sys.stderr)
    return 1 if report.broken else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
