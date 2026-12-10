"""Python emission for `scripts/gen-sdk-types.py`.

Kept apart from the driver because it is the half with a real design decision in
it: Python's typing cannot express "one of these shapes, discriminated by the
`type` key" inside a single dict type, so an internally tagged enum becomes one
`TypedDict` per arm (`WsResponseQueryOk`, `WsRequestListSessions`, …) plus a union
alias under the enum's own name. A host that checks `frame["type"]` then sees the
right keys, which is the entire point of the discriminant.

Two rules carry over from the protocols' versioning policy: a key is
`NotRequired` exactly when the schema does not require it, and unknown keys
survive at runtime because nothing here strips what it does not model.
"""

from __future__ import annotations

import re

RUST_LINK = re.compile(r"\[`([^`]+)`\]")

HEADER = '''"""Types for {label}.

Generated from the committed schema by `scripts/gen-sdk-types.py` — edit the
schema, not this file.

A key is `NotRequired` exactly when the schema does not require it: both
protocols add fields without a version bump, so a reader must not demand one.
Unknown keys survive at runtime, and `dict[str, object]` marks a payload the
schema deliberately passes through unmodelled.
"""

from __future__ import annotations

from typing import Literal, NotRequired, TypedDict
'''


def pascal(tag: str) -> str:
    return "".join(part.capitalize() for part in tag.replace("-", "_").split("_"))


def one_line(text: str) -> str:
    """The first sentence of a schema description, Rust doc links flattened."""
    text = RUST_LINK.sub(r"\1", (text or "").strip()).replace("`", "")
    if not text:
        return ""
    first = " ".join(part.strip() for part in text.split("\n") if part.strip())
    head = first.split(". ")[0].strip()
    if len(head) > 92:
        head = head[:89].rsplit(" ", 1)[0] + "..."
    return head.rstrip(".")


def ref_name(ref: str) -> str:
    if not ref.startswith("#/$defs/"):
        raise ValueError(f"only local definitions are supported: {ref}")
    return ref[len("#/$defs/") :]


def py_render(node: object) -> str:
    if not isinstance(node, dict):
        return "object"
    if "$ref" in node:
        return ref_name(node["$ref"])
    if "const" in node:
        return f"Literal[{node['const']!r}]"
    for key in ("anyOf", "oneOf"):
        arms = node.get(key)
        if arms:
            return " | ".join(sorted({py_render(arm) for arm in arms}))
    if "enum" in node:
        return " | ".join(f"{value!r}" for value in node["enum"])
    types = node.get("type")
    if isinstance(types, list):
        rest = [arm for arm in types if arm != "null"]
        base = py_render({"type": rest[0] if len(rest) == 1 else rest}) if rest else "None"
        return f"{base} | None" if "null" in types else base
    if types == "array":
        return f"list[{py_render(node.get('items') or {})}]"
    if types == "object":
        if node.get("properties"):
            raise ValueError("python: an inline nested object would need its own name")
        return "dict[str, object]"
    return {
        "string": "str",
        "integer": "int",
        "number": "float",
        "boolean": "bool",
        "null": "None",
    }.get(types if isinstance(types, str) else "", "object")


def py_class(name: str, bases: list[str], doc: str, fields: dict[str, str]) -> str:
    signature = ", ".join([*bases, "TypedDict"]) if bases else "TypedDict"
    lines = [f"class {name}({signature}):"]
    lines.append(f'    """{doc}"""')
    for field, annotation in fields.items():
        lines.append(f"    {field}: {annotation}")
    if not fields:
        lines.append("    pass")
    return "\n".join(lines)


def py_tag(properties: dict) -> str | None:
    for key in ("type", "event", "subtype"):
        const = (properties.get(key) or {}).get("const")
        if isinstance(const, str):
            return const
    return None


def py_fields(properties: dict, required: set[str]) -> dict[str, str]:
    fields: dict[str, str] = {}
    for name, schema in properties.items():
        rendered = py_render(schema)
        fields[name] = rendered if name in required else f"NotRequired[{rendered}]"
    return fields


def py_definition(name: str, node: dict, own_keys: dict[str, set[str]]) -> tuple[list[str], str | None]:
    """(class declarations, union alias or None) for one `$defs` entry."""
    arms = node.get("oneOf") or node.get("anyOf")
    envelope = node.get("properties") or {}
    envelope_required = set(node.get("required", []))

    if isinstance(arms, list) and arms:
        # A union of scalar branches (`{"oneOf": [{"const": "approved", …}]}`) is
        # just a Literal alias; wrapping each branch in an empty TypedDict would
        # describe nothing and hide the values a reader actually compares.
        if all(
            isinstance(arm, dict) and not (arm.get("properties") or "$ref" in arm) for arm in arms
        ):
            literals = sorted(
                {value for arm in arms for value in re.findall(r"'([^']*)'", py_render(arm))}
            )
            if literals:
                # `Literal["a", "b"]` is the canonical spelling; a PEP 604 union
                # inside `Literal[...]` is newer and not every tool accepts it.
                rendered = ", ".join(f"{value!r}" for value in literals)
                return [f"{name} = Literal[{rendered}]"], None
            return [f"{name} = " + " | ".join(sorted({py_render(arm) for arm in arms}))], None

        members: list[str] = []
        classes: list[str] = []
        for index, arm in enumerate(arms):
            if not isinstance(arm, dict):
                continue
            arm_props = arm.get("properties") or {}
            if "$ref" in arm and not arm_props:
                members.append(ref_name(arm["$ref"]))
                continue
            tag = py_tag(arm_props)
            base = ref_name(arm["$ref"]) if "$ref" in arm else None
            # A referenced TypedDict already declares its keys; restate only what
            # the arm adds (usually the discriminant), or Python rejects the
            # duplicate annotation in a subclass.
            inherited = own_keys.get(base, set()) if base else set()
            merged = {k: v for k, v in {**envelope, **arm_props}.items() if k not in inherited}
            required = (envelope_required | set(arm.get("required", []))) - inherited
            class_name = f"{name}{pascal(tag)}" if tag else f"{name}Arm{index}"
            doc = f"{name} variant `{tag}`." if tag else f"{name} arm {index}."
            classes.append(py_class(class_name, [base] if base else [], doc, py_fields(merged, required)))
            members.append(class_name)
        alias = f"{name} = " + " | ".join(dict.fromkeys(members)) if members else None
        return classes, alias

    if node.get("type") == "object" or "properties" in node:
        doc = one_line(node.get("description", "")) or f"{name}."
        fields = py_fields(envelope, envelope_required)
        if not fields:
            # `additionalProperties: true` with no modelled keys: a free object.
            return [f"{name} = dict[str, object]  # {doc}"], None
        return [py_class(name, [], doc, fields)], None

    return [f"{name} = {py_render(node)}"], None



def _ordered(classes: list[str]) -> list[str]:
    """Emit each class after the ones it inherits.

    `from __future__ import annotations` defers field annotations, but a
    TypedDict's *bases* are evaluated when the class is created, so an arm that
    narrows a referenced frame (ControlRequestBody's elicitation arm inherits
    ElicitationRequest) must not be emitted before it. The schemas list
    definitions alphabetically, which gets that wrong.
    """
    declarations = [
        match.group(1)
        for match in (re.match(r"class (\w+)\(([^)]*)\)", chunk) for chunk in classes)
        if match
    ]
    defined = {
        re.match(r"class (\w+)\(([^)]*)\)", chunk).group(1): chunk
        for chunk in classes
        if re.match(r"class (\w+)\(([^)]*)\)", chunk)
    }
    bases_of = {
        name: [
            base.strip()
            for base in re.match(r"class (\w+)\(([^)]*)\)", chunk).group(2).split(",")
            if base.strip() and base.strip() != "TypedDict"
        ]
        for chunk in classes
        for name in ([re.match(r"class (\w+)\(([^)]*)\)", chunk).group(1)] if chunk.startswith("class ") else [])
    }
    # Aliases and free-object assignments carry no inheritance to sequence, so
    # they keep their schema order after the classes.
    others = [chunk for chunk in classes if not re.match(r"class (\w+)\(([^)]*)\)", chunk)]
    ordered: list[str] = []
    seen: set[str] = set()

    def visit(name: str, stack: frozenset[str] = frozenset()) -> None:
        if name in seen or name not in defined or name in stack:
            return
        for base in bases_of[name]:
            visit(base, stack | {name})
        seen.add(name)
        ordered.append(defined[name])

    for name in declarations:
        visit(name)
    return [*ordered, *others]


def emit_python(schema: dict, label: str, root_name: str) -> str:
    defs = schema.get("$defs", {})
    own_keys = {name: set((node.get("properties") or {}).keys()) for name, node in defs.items()}

    out = [HEADER.format(label=label).rstrip("\n"), ""]
    classes: list[str] = []
    aliases: list[tuple[str, str]] = []
    for name, node in defs.items():
        declared, alias = py_definition(name, node, own_keys)
        classes.extend(declared)
        if alias:
            aliases.append((name, alias))
    for chunk in _ordered(classes):
        out += [chunk, ""]
    for _, alias in aliases:
        out += [alias, ""]

    members = [
        ref_name(arm["$ref"])
        for arm in (schema.get("oneOf") or schema.get("anyOf") or [])
        if isinstance(arm, dict) and "$ref" in arm
    ]
    if members:
        out += [f"{root_name} = " + " | ".join(members), ""]

    # The `type` discriminants of the root union. Emitted rather than hand-listed
    # by the client: a tolerant reader skips unknown kinds, but if the skip-list
    # were curated by hand then a frame kind added to the protocol would be
    # silently dropped by an SDK that had never heard of it — the opposite of what
    # "tolerant" is for.
    tags = sorted(
        {
            const["const"]
            for arm in (schema.get("oneOf") or schema.get("anyOf") or [])
            if isinstance(arm, dict)
            for const in [(arm.get("properties") or {}).get("type") or {}]
            if isinstance(const.get("const"), str)
        }
    )
    if tags:
        listed = ", ".join(f"{tag!r}" for tag in tags)
        out += [f"FRAME_TYPES = frozenset({{{listed}}})", ""]

    exported = list(dict.fromkeys([*defs, *(name for name, _ in aliases), root_name]))
    listed = "\n    ".join(f'"{name}",' for name in exported)
    out += ["__all__ = [", f"    {listed}", "]", ""]
    return "\n".join(out)
