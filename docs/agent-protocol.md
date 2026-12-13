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
`EngineEvent` directly (see [core.md](core.md)). Building something else on these
frames? [building-surfaces.md](building-surfaces.md).

## Handshake

The first line of the stream is always the handshake:

```json
{"type":"system","subtype":"init","session_id":"abc123","model":"claude-...",
 "protocol_version":1,
 "capabilities":{"stream_events":true,"can_use_tool":true,"tool_input_in_stream":false},"permission_mode":"default"}
```

It is deliberately boring: a version integer and a flat capability map, so a
host can parse it before it has any typed model of the rest of the stream.

| Capability | Meaning when `true` |
|---|---|
| `stream_events` | raw model-API events arrive as `stream_event` frames |
| `can_use_tool` | tool approvals are asked with `control_request` frames on stdout and answered with `control_response` frames on stdin |
| `elicitation` | the agent's clarification questions are asked with `control_request` frames (subtype `elicitation`) and answered with `control_response` frames carrying the selections |
| `tool_input_in_stream` | `tool_use` frames carry the tool's own input, not a summary (`--verbose-tool-input`) |
| `mod_ui` | a mod runtime is installed, so the host may press a mod's button with a `mod_action` frame on stdin (§Mod UI) |

Beside the map sits one field a host needs and no capability can express:
`permission_mode`, the mode this run settled on (`default`, `accept-edits`, `plan`,
`dont-ask`, `auto`, `bypass-permissions`), read after settings, the ancestor walk and
`--dangerously-skip-permissions` were all applied. It is not a capability because it
does not add or remove frames: `can_use_tool: true` and `permission_mode: "plan"`
together mean the approval channel is wired and this run will not use it, because a
gated tool is denied without asking. Absent when no mode was resolved, rather than
guessed.

A host branches on the capability keys, not on the version alone, and not on
the binary's `--version`: a key missing from the handshake means this run
will not produce the frames or accept the responses the key describes.

One setup fact bites before any frame is read: **a config home that has never
been initialised makes the first run interactive.** With no version marker in
`settings.json` the CLI asks the person onboarding questions, and it asks them
on the same stdin the control channel answers on — so a host that pipes a
control response into a fresh config home can watch its answer get consumed by
a prompt, and the turn ends `error_during_execution`. Hosts that drive the
binary headless should point `CLAUDE_CONFIG_DIR` at a seeded directory (the
Rust suites and `sdks/typescript`'s E2E all write
`{"config_version": 4, …}` first); it is a setup precondition, not a protocol
rule, which is why it lives here rather than in the frame catalog.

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
- adding an inbound frame kind the host chooses whether to send (gated by a
  capability key — `mod_action` arrived this way, under `mod_ui`, without a
  version bump: a host that never presses is unaffected by the run accepting
  presses),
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
| `assistant` | agent → host | a complete model step: `message.content` blocks (`text`, `tool_use`), `parent_tool_use_id` when nested under a sub-agent tool use. A **content-less** assistant frame is a message-stats frame: its `message.usage` (dual-named, same keys as the `result` frame's) and `message.stop_reason` describe the provider message that just ended — which turn spent what, and whether it stopped by choice or at the ceiling. Hosts that ignore unknown message fields see an empty assistant turn; tolerant readers must not assume `content` is non-empty |
| `user` | agent → host | injected user content: queued input or `tool_result` blocks |
| `system` | agent → host | notices, discriminated by `subtype`: `init` (§Handshake), `compact_boundary`, `compaction`, `status`, `informational`, `mod_ui`, `mod_panel` (§Mod UI) |
| `result` | agent → host | the turn's one closing frame (§Results) |
| `stream_event` | agent → host | a raw model-API event forwarded unmodified (`content_block_delta`, `message_start`, …) |
| `control_request` | agent → host | an out-of-band question — today `can_use_tool` (§Approvals) and `elicitation` (§Elicitations) |
| `control_response` | **host → agent** | the answer to a `control_request`, written to the agent's stdin |
| `mod_action` | **host → agent** | a press of a button a mod drew, written to the agent's stdin (§Mod UI) |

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

## Mod UI (`mod_ui`, `mod_action`)

Mods draw. What they draw crosses this protocol as data, not as pixels: an
element tree that any surface renders in its own idiom. The frames are
`system`/`mod_ui` (a block for the transcript) and `system`/`mod_panel`
(persistent slot changes), and both travel whether or not anyone can click:

```json
{"type":"system","subtype":"mod_ui","session_id":"abc123",
 "elements":[{"type":"box","title":"Report","children":[
   {"type":"text","text":"checked src/lib.rs","style":"dim"},
   {"type":"button","label":"Show details","id":"show-details"}]}]}

{"type":"system","subtype":"mod_panel","session_id":"abc123",
 "updates":[{"op":"set","slot":"status","elements":[{"type":"text","text":"3 open","style":"plain"}]}]}
```

Three element types (`text` with a `style` of `plain`/`bold`/`dim`/`warning`/
`error`/`notice`, `box` with optional `title` and children, `button` with
`label` and `id`) and two panel ops (`set`, `clear`, applied in order to slots
the host owns; at most four slots, depth 32, 1,024 elements per tree — the same
caps the terminal enforces). Panels are updates rather than a whole new panel set
on purpose: a mod that knows one slot must not be able to erase another's.

To press a button, the host writes the id to stdin:

```json
{"type":"mod_action","id":"show-details"}
```

That is the whole exchange. A press answers no `control_request`, so it carries
no `request_id` and gets no reply of its own: what the mod's handler returned
arrives as **new** `mod_ui` / `mod_panel` frames, which is why the press is its
own frame type instead of a third control subtype — a `control_request` would
promise the agent is waiting, and it is not. An id with no handler is ignored by
the runtime (a host that guesses presses nothing); an activation that *fails* —
the worker out of its reply budget, the timeout breaker tripped — is reported as
a `system`/`informational` frame, because waiting for a repaint that will not
come is the one thing a host cannot debug.

A press is routed while a turn is running; between turns nothing reads stdin, so
a host that presses after the closing `result` is racing the process exiting.

The capability `mod_ui` says a runtime is installed and presses will be routed.
The frames themselves are not gated: a host that only renders can follow them
even in a run where nothing can answer a click.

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

The subprocess wrapper lives in this repository, at
[`sdks/typescript`](../sdks/typescript): its frame types are generated from
`schemas/protocol-v1.json` (`python3 scripts/gen-sdk-types.py`, drift-guarded in
CI) rather than hand-copied, and its tests drive the built `codape` binary
against the static provider the Rust suites use. The daemon wrapper lives beside it
(`CodapeSession`): version negotiation, reattach, `list_sessions`,
`resume_session`, prompts, questions and mod buttons, over Node's built-in
`WebSocket` — still no runtime dependency.

[`sdks/python`](../sdks/python) is the same subprocess transport for Python
(standard library only, `TypedDict`s generated from the identical schema, tests
against the real binary). It carries the daemon's frame types too but no daemon
client: Python's WebSocket needs a third-party dependency, and pulling one in to
half-build a client is the wrong trade for a wrapper. If you need the socket from
Python, the contract is `schemas/daemon-ws-v1.json` and the TypeScript client is
the reference implementation.

Anything else a host builds pins against this file and the schema; the SDK adds
no protocol of its own and is not a place to negotiate one quietly.
