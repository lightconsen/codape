# Agent protocol (stream-json)

`codape -p --output-format stream-json` speaks a line-delimited JSON protocol:
one JSON object per line on stdout, and — when the run needs an answer from
its host — a reply channel on stdin. This document is the contract; the code
of record is [`crates/events/src/protocol.rs`](../crates/events/src/protocol.rs),
and the machine-readable form of the contract is
[`schemas/protocol-v1.json`](../schemas/protocol-v1.json).

A surface that embeds codape as a subprocess — the SDK wrappers, a benchmark
harness, an editor panel driving the daemon — reads this protocol. The
terminal REPL does not: it is the in-process surface and consumes
[`EngineEvent`](./surfaces.md) directly.

## Handshake

The first line of the stream is always the handshake:

```json
{"type":"system","subtype":"init","session_id":"abc123","model":"claude-...",
 "protocol_version":1,
 "capabilities":{"stream_events":true,"can_use_tool":true,"tool_input_in_stream":false}}
```

It is deliberately boring: a version integer and a flat capability map, so a
host can parse it before it has any typed model of the rest of the stream.

| Capability | Meaning when `true` |
|---|---|
| `stream_events` | raw model-API events arrive as `stream_event` frames |
| `can_use_tool` | tool approvals are asked with `control_request` frames on stdout and answered with `control_response` frames on stdin |
| `elicitation` | the agent's clarification questions are asked with `control_request` frames (subtype `elicitation`) and answered with `control_response` frames carrying the selections |
| `tool_input_in_stream` | `tool_use` frames carry the tool's own input, not a summary (`--verbose-tool-input`) |

A host branches on the capability keys, not on the version alone, and not on
the binary's `--version`: a key missing from the handshake means this run
will not produce the frames or accept the responses the key describes.

## Versioning policy

`protocol_version` is bumped **only** for changes a tolerant reader cannot
absorb:

- removing a field a host may already read,
- retyping a field,
- changing the meaning of a subtype or discriminant,
- adding a frame kind that a host must *answer* (inbound semantics).

These do **not** bump the version — they ride on capabilities or on the
reader rules below:

- adding a new `system` subtype,
- adding an optional field that readers already ignore when absent,
- adding an outbound frame kind (unknown kinds are skipped, so they are
  additive by definition).

### Reader rules (tolerant reader, strict writer)

1. Parse each line as generic JSON; dispatch on `.type`. An unknown `.type`
   is skipped, never fatal.
2. Within a known `.type`, dispatch on `.subtype` where present; an unknown
   `system` subtype is skipped.
3. Ignore unknown fields. Every frame may grow fields without a version bump.

The agent's own writer never emits two `result` frames per turn (the
[`Turn`](../crates/events/src/protocol.rs) guard in `codape-events` makes it unrepresentable)
and never sends a frame a tolerant reader must understand to stay correct.

## Frame catalog

| `type` | Direction | Shape |
|---|---|---|
| `assistant` | agent → host | a complete model step: `message.content` blocks (`text`, `tool_use`), `parent_tool_use_id` when nested under a sub-agent tool use |
| `user` | agent → host | injected user content: queued input or `tool_result` blocks |
| `system` | agent → host | notices, discriminated by `subtype`: `init` (§Handshake), `compact_boundary`, `status` |
| `result` | agent → host | the turn's one closing frame (§Results) |
| `stream_event` | agent → host | a raw model-API event forwarded unmodified (`content_block_delta`, `message_start`, …) |
| `control_request` | agent → host | an out-of-band question — today only `can_use_tool` (§Approvals) |
| `control_response` | **host → agent** | the answer to a `control_request`, written to the agent's stdin |

## Results

Exactly one `result` frame closes each turn, including a failed or interrupted
turn. `is_error` is `true` for every subtype except `success`. Subtypes:

`success`, `error_max_turns`, `error_max_output_tokens`,
`error_during_execution`, `error_no_output`, `error_stream_interrupted`,
`error_loop_detected`, `interrupted`.

The frame carries `duration_ms`, `num_turns`, `session_id`, the final text in
`result` when there is one, and unmodelled extras (`usage`, `total_cost_usd`)
preserved verbatim.

## Approvals (`can_use_tool`)

When a tool call needs a person and the host asked for the protocol, the run
does not hang on a terminal it does not have. It emits:

```json
{"type":"control_request","request_id":"r7",
 "request":{"subtype":"can_use_tool","tool_name":"bash",
            "input":{"command":"cargo test"},"reason":"...",
            "allow_session":true}}
```

The host answers on stdin, echoing `request_id`:

```json
{"type":"control_response","response":{"subtype":"success","request_id":"r7",
 "response":{"behavior":"allow_session","message":""}}}
```

`behavior` is `allow`, `allow_session`, or `deny`. A host that cannot answer
uses `{"subtype":"error","request_id":"r7","error":"..."}`; the agent fails
the tool call closed, it does not fall through to running it. A response that
never arrives keeps the tool waiting — the run's timeout is the backstop, so
hosts should answer (or error) as soon as a request is read.

`allow_session` is honored only when the request set `allow_session: true`.

## Elicitations (`elicitation`)

When the agent finishes an answer with a short question, it can ask the host
to resolve it before the turn closes. The request travels on the same channel
as approvals, under a second subtype:

```json
{"type":"control_request","request_id":"elic_1",
 "request":{"subtype":"elicitation","questions":[
   {"question":"Which option should I use?","header":"Query",
    "options":[{"label":"Continue","description":""}],"multi_select":false}]}}
```

The host answers by echoing `request_id`:

```json
{"type":"control_response","response":{"subtype":"success","request_id":"elic_1",
 "response":{"behavior":"respond","message":"",
             "elicitation":{"answers":[{"header":"Query","selected":["Continue"]}]}}}}
```

`behavior` is `respond` (with `elicitation.answers`, one per `header`) or
`cancel` (the host declines; the turn proceeds with the question unanswered).
Like approvals there is no answer timeout — but a host that closes stdin
before answering leaves the engine waiting.

## The schema and its guard

[`schemas/protocol-v1.json`](../schemas/protocol-v1.json) is a JSON Schema
(2020-12) generated from the frame types:

```sh
cargo run -p codape-events --bin codape-events-schema > schemas/protocol-v1.json
```

It is never hand-edited. Two guards hold the generated file and the code
together, so "the wire changed but the contract did not" is a failed check
rather than a stale document:

- `cargo test -p codape-events --lib` compares the generated schema with the
  committed file byte for byte;
- CI runs `scripts/check-protocol-schema.py` (job *Protocol schema*), which
  does the same through the binary.

When the guard fires, regenerate and review the diff as part of the change:
an additive field is a normal diff; anything a tolerant reader cannot skip is
a version bump and belongs with a section in this file.

## SDKs

The SDKs are thin wrappers over this contract; they add no protocol of their
own.

- **Subprocess transport** (the shape above): a wrapper spawns
  `codape -p --output-format stream-json`, writes the prompt, reads lines, and
  — when `can_use_tool` is in the handshake — answers `control_request`s from
  a host callback. Types are generated from `schemas/protocol-v1.json`.
- **Daemon transport**: `codape serve` speaks a WebSocket protocol of its own —
  sessions that outlive their connection, version negotiation on the auth frame,
  `list_sessions` and `resume_session`. It is documented in
  [server-protocol.md](server-protocol.md) and pinned by
  [`schemas/daemon-ws-v1.json`](../schemas/daemon-ws-v1.json), guarded by the
  same CI job as this one. The two protocols carry the same elicitation and
  approval shapes, so a surface that renders one can render the other.
- **MCP transport**: `codape mcp serve` already exposes the same session as an
  MCP server; consumers that are MCP clients should not need the subprocess
  wrapper at all. MCP carries its own version negotiation, so this surface is
  versioned by the MCP spec, not by `protocol_version`.

The wrappers live outside this repository; this file and the schema are the
interface they pin against.
