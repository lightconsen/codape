#!/usr/bin/env python3
"""Generate the SDK's frame types from the committed wire schemas.

The two schemas are the contract (docs/agent-protocol.md,
docs/server-protocol.md); an SDK that hand-copied them would drift the way a
hand-edited schema would. This script turns each schema's `$defs` into type
declarations, and the generated files are committed so a consumer can read them
without a build step:

    python3 scripts/gen-sdk-types.py            # write them
    python3 scripts/gen-sdk-types.py --check    # fail if they are stale

Two rules shape the mapping, both inherited from the protocols' tolerant-reader
policy:

- **Every field the schema does not require is optional in TypeScript.** A
  reader that demanded a field the writer stopped sending would break exactly
  the way the versioning policy forbids, so `required` is the only source of
  presence.
- **Unknown keys survive.** `additionalProperties` objects get an index
  signature rather than a closed shape, because both protocols add fields
  without a version bump and a host is meant to ignore what it does not know
  — not lose it when it round-trips a frame.

The generator understands the constructs the two schemas actually use: object
definitions with `$ref`s, `anyOf`/`oneOf` unions (including the null arm that
means "optional but presentable as null"), `const` discriminants, arrays, and
free-form values. A schema construct outside that set is an error rather than a
silent `unknown`, so the guard fails loudly instead of quietly weakening a type.
"""
from __future__ import annotations

import argparse
import json
import re
import pathlib
import subprocess
import sys

from sdk_types_python import emit_python

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Each entry: (schema path, output path, generator label, root union type name).
# Each entry: (schema, TypeScript output, Python output, label, root union name).
TARGETS = [
    (
        ROOT / "schemas" / "protocol-v1.json",
        ROOT / "sdks" / "typescript" / "src" / "protocol.generated.ts",
        ROOT / "sdks" / "python" / "codape_sdk" / "protocol_generated.py",
        "codape-events (stream-json)",
        "ProtocolMessage",
    ),
    (
        ROOT / "schemas" / "daemon-ws-v1.json",
        ROOT / "sdks" / "typescript" / "src" / "daemon.generated.ts",
        ROOT / "sdks" / "python" / "codape_sdk" / "daemon_generated.py",
        "codape-server (daemon WebSocket)",
        "DaemonFrame",
    ),
]

class SchemaError(Exception):
    """A schema construct this generator refuses to guess about."""


RUST_LINK = re.compile(r"\[`([^`]+)`\]")


def clean(text: str) -> str:
    """Drop the Rust-doc syntax the descriptions were written with.

    A description like ``[`ControlRequestFrame`]`` points at a Rust item; to a
    TypeScript reader that is noise, so the link keeps its target and loses its
    brackets.
    """
    return RUST_LINK.sub(r"\1", text)


def comment(text: str, indent: str) -> list[str]:
    """Render a JSON Schema `description` as a JSDoc comment."""
    text = clean(text or "")
    if not text.strip():
        return []
    body = []
    for paragraph in text.strip().split("\n\n"):
        body.extend(f" {line}".rstrip() for line in paragraph.split("\n"))
        body.append("")
    while body and body[-1] == "":
        body.pop()
    if len(body) == 1:
        return [f"{indent}/**{body[0]} */"]
    return [f"{indent}/**"] + [f"{indent}*{line}".rstrip() for line in body] + [f"{indent}*/"]


def ref_name(ref: str) -> str:
    if not ref.startswith("#/$defs/"):
        raise SchemaError(f"only local definitions are supported: {ref}")
    return ref[len("#/$defs/") :]


def render(node: dict, defs: dict, stack: list[str]) -> str:
    """TypeScript for one schema node."""
    if "$ref" in node:
        name = ref_name(node["$ref"])
        # A recursive definition is referenced by name; the definition itself is
        # emitted separately, so no expansion happens here.
        del stack
        return name

    if "const" in node:
        return json.dumps(node["const"])

    any_of = node.get("anyOf") or node.get("oneOf")
    if any_of:
        arms = [render(branch, defs, stack) for branch in any_of]
        # `["string", "null"]` and friends read better as `string | null`, and
        # a union with a single arm is just that arm.
        return " | ".join(dict.fromkeys(arms))

    if "enum" in node:
        return " | ".join(json.dumps(value) for value in node["enum"])

    types = node.get("type")
    if isinstance(types, list):
        # `["string", "null"]` is an optional-present-as-null field, not a
        # choice a caller makes.
        rest = [arm for arm in types if arm != "null"]
        base = render({"type": rest if len(rest) > 1 else rest[0]}, defs, stack) if rest else "never"
        return f"{base} | null" if "null" in types else base

    if types == "object" or "properties" in node:
        # An inline object with no named definition: structural, so inline it.
        return render_inline_object(node, defs, stack)

    if types == "array":
        return render_array(node, defs, stack)

    if types in ("string",):
        return "string"
    if types in ("integer", "number"):
        return "number"
    if types == "boolean":
        return "boolean"
    if types == "null":
        return "null"
    if types is None:
        # No `type` and no combinators means "any JSON" — the schemas use that
        # for payloads deliberately passed through unmodelled.
        return "unknown"
    raise SchemaError(f"unsupported schema node: {json.dumps(node)[:160]}")


def render_array(node: dict, defs: dict, stack: list[str]) -> str:
    items = node.get("items")
    # `items: true` is a boolean schema meaning "anything"; the schemas use it
    # where a payload is deliberately unmodelled.
    if items is None or items is True:
        return "unknown[]"
    inner = render(items, defs, stack)
    # Union members need parentheses inside an array type.
    return f"({inner})[]" if " | " in inner else f"{inner}[]"


def render_inline_object(node: dict, defs: dict, stack: list[str]) -> str:
    props = node.get("properties", {})
    required = set(node.get("required", []))
    parts = []
    for name, schema in props.items():
        field = name if name.isidentifier() else json.dumps(name)
        mark = "" if name in required else "?"
        parts.append(f"{field}{mark}: {render(schema, defs, stack)}")
    if node.get("additionalProperties") is True:
        parts.append("[key: string]: unknown")
    if not parts:
        return "Record<string, unknown>"
    return "{ " + "; ".join(parts) + " }"


def render_definition(name: str, node: dict, defs: dict) -> list[str]:
    lines = comment(node.get("description", ""), "")
    if "const" in node:
        return [*lines, f"export const {name} = {json.dumps(node['const'])};"]
    if node.get("type") == "object" or "properties" in node:
        arms = node.get("oneOf") or node.get("anyOf")
        if arms and node.get("properties"):
            # A flattened tagged enum: the envelope's own fields intersected
            # with one arm per payload kind. Rendering only `properties` here
            # would type the frame as its envelope and drop every payload the
            # protocol actually sends.
            body = render_object_type(name, {**node, "oneOf": None, "anyOf": None}, defs)
            out = [*lines, f"export type {name} =", *body[:-1], body[-1] + " & ("]
            for arm in arms:
                out.append(f"  | {render(arm, defs, [name])}")
            out.append(");")
            return out
        body = render_object_type(name, node, defs)
        return [*lines, f"export type {name} =", *body[:-1], body[-1] + ";"]
    if "anyOf" in node or "oneOf" in node or "enum" in node or "type" in node:
        return [*lines, f"export type {name} = {render(node, defs, [name])};"]
    if not node:
        return [*lines, f"export type {name} = unknown;"]
    raise SchemaError(f"{name}: unsupported definition {json.dumps(node)[:160]}")


def render_object_type(name: str, node: dict, defs: dict) -> list[str]:
    props = node.get("properties", {})
    required = set(node.get("required", []))
    stack = [name]
    out = ["{"]
    for field, schema in props.items():
        out.extend(comment(schema.get("description", ""), "  "))
        mark = "" if field in required else "?"
        key = field if field.isidentifier() else json.dumps(field)
        out.append(f"  {key}{mark}: {render(schema, defs, stack)};")
    if node.get("additionalProperties") is True:
        out.append("  // Additional members are preserved rather than dropped.")
        out.append("  [key: string]: unknown;")
    if len(out) == 1:
        out.append("  [key: string]: unknown;")
    out.append("}")
    return out


def root_union(node: dict, name: str) -> list[str]:
    """The root `oneOf`: each arm is a `$ref` narrowed by its `type` discriminant."""
    arms = node.get("oneOf") or node.get("anyOf")
    if not arms:
        return []
    lines = [
        "/**",
        "* One frame on the wire, as the schema's root union.",
        "*",
        "* Each arm keeps its discriminant: the tagged fields are what a reader",
        "* dispatches on, and TypeScript can narrow on them.",
        " */",
        f"export type {name} =",
    ]
    for arm in arms:
        ref = arm.get("$ref")
        if not ref:
            raise SchemaError(f"{name}: a root arm is not a definition reference")
        base = ref_name(ref)
        tag = (arm.get("properties") or {}).get("type", {}).get("const")
        if tag is None:
            lines.append(f"  | {base}")
        else:
            lines.append(f"  | ({base} & {{ type: {json.dumps(tag)} }})")
    lines[-1] += ";"
    return lines


def emit(schema: dict, source_label: str, root_name: str) -> str:
    defs = schema.get("$defs", {})
    out = [
        "// GENERATED by scripts/gen-sdk-types.py from schemas — edit the schema, not this file.",
        f"// Source: {source_label}. Regenerate with `python3 scripts/gen-sdk-types.py`.",
        "//",
        "// A field is optional here exactly when the schema does not require it: both",
        "// protocols add fields without a version bump, so demanding one would break a",
        "// peer that is following the documented rules.",
        "",
    ]
    for name, node in defs.items():
        out.extend(render_definition(name, node, defs))
        out.append("")
    union = root_union(schema, root_name)
    if union:
        union[-1] = union[-1] + ";" if not union[-1].endswith(";") else union[-1]
    out.extend(union)
    out.append("")
    return "\n".join(out)


def regenerate_check() -> None:
    """Fail when a committed generated file disagrees with a stale schema."""
    for schema_path, _out, _label, _name in TARGETS:
        package, binary = SCHEMA_BIN[schema_path.name]
        result = subprocess.run(
            ["cargo", "run", "--quiet", "-p", package, "--bin", binary],
            capture_output=True,
            text=True,
            cwd=ROOT,
            check=False,
        )
        if result.returncode != 0:
            sys.exit(f"{binary} failed:\n{result.stderr}")
        if json.loads(result.stdout) != json.loads(schema_path.read_text()):
            sys.exit(
                f"{schema_path} is stale against the code; regenerate the schema "
                f"(see scripts/check-protocol-schema.py) before the SDK types"
            )



def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        help="exit non-zero when a committed generated file is stale",
    )
    args = parser.parse_args()

    # The schema-vs-code guard is scripts/check-protocol-schema.py's job; this
    # one only compares the committed derived files with their schemas, which is
    # where "the protocol changed and the SDK types did not" shows up.
    stale = []
    for schema_path, out_path, py_path, label, root_name in TARGETS:
        schema = json.loads(schema_path.read_text())
        text = emit(schema, label, root_name)
        py = emit_python(schema, label, root_name)
        if args.check:
            for derived, expected in ((out_path, text), (py_path, py)):
                current = derived.read_text() if derived.exists() else ""
                if current != expected:
                    stale.append(str(derived))
            continue
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(text)
        print(f"wrote {out_path.relative_to(ROOT)}")
        py_path.parent.mkdir(parents=True, exist_ok=True)
        py_path.write_text(py)
        print(f"wrote {py_path.relative_to(ROOT)}")

    if stale:
        sys.exit(
            "generated SDK types are stale:\n  "
            + "\n  ".join(stale)
            + "\nregenerate with: python3 scripts/gen-sdk-types.py"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
