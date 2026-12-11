# Building a surface on codape

Codape ships **one** first-party surface — the terminal. Everything else (an
editor panel, a desktop window, a web app, a chat product, a benchmark harness)
is expected to be built on the interfaces, not forked out of the CLI. This
document is the map of those interfaces and the list of things that will
otherwise cost you a day.

If you only want the wire format, read
[agent-protocol.md](agent-protocol.md) (subprocess, line-delimited JSON) and
[server-protocol.md](server-protocol.md) (daemon, WebSocket). If you want to know
what counts as a surface, read [surfaces.md](surfaces.md). This file is about
**choosing and wiring one up**.

## Pick a transport

| Transport | Use it when | You get | You are responsible for |
|---|---|---|---|
| **Subprocess stream-json** — `codape -p --output-format stream-json` | one turn per process, a harness, a script, a CI job, a surface that starts a session and follows it | the full turn: `assistant`/`user`/`result`/`stream_event` frames, plus `control_request` prompts and `system`/`mod_*` frames | spawning, reading stdout, answering on stdin, killing the child |
| **Daemon WebSocket** — `codape serve` | a long-lived product: many sessions, reconnects, a UI that stays open | everything the subprocess gives, per session, plus `list_sessions`, `resume_session`, reattach, version negotiation, `command` resolution | the socket lifecycle, session identity, the auth token |
| **MCP** — `codape mcp serve` | the consumer is already an MCP client (agents, editors with MCP support) | tools and prompts as MCP resources; sessions as tool calls | nothing protocol-shaped: MCP versioning applies, not `protocol_version` |

The three are not interchangeable in capability. MCP is the cheapest to adopt and
the least able to stream a turn; the subprocess transport streams a turn but has
one process per session; only the daemon holds sessions across client
restarts. An editor that wants *both* an MCP tool surface and a live transcript
uses MCP for tools and the daemon for the session — which is exactly what
`codape ide bridge` does (see
[mcp.md](mcp.md#reaching-a-running-session-from-an-editor)).

## The contract is generated, not described

Two schemas are the machine-readable form of both wire protocols, and both are
generated from the Rust types that emit them:

```
schemas/protocol-v1.json      ← codape-events      (cargo run -p codape-events --bin codape-events-schema)
schemas/daemon-ws-v1.json     ← codape-server      (cargo run -p codape-server --bin codape-daemon-schema)
```

CI fails if a wire type changes without regenerating its schema
(`scripts/check-protocol-schema.py`, job *Protocol schema*), and the SDKs' types
are generated from the schemas (`scripts/gen-sdk-types.py`, checked by
`--check` in the *SDK* jobs). Practical consequences:

- **The daemon's element tree is in its schema; the stream's is not yet.**
  `mod_ui`/`mod_panel` payloads on the socket carry `UiElement` / `ModPanelUpdate`
  definitions, so a renderer's types generate. On `--output-format stream-json` the same
  tree arrives inside a `system` frame (`subtype: "mod_ui"`), which the schema admits any
  shape of — `SystemFrame` is open by design, because the stream grows subtypes without a
  version bump. Validate the socket payloads; treat the stream's tree against the
  conformance vectors until it gets a typed frame of its own.

- **Generate your types from these files.** Do not transcribe frame shapes from
  prose; the prose is the explanation, the schema is the contract.
- **Ignore what you do not know, always.** Both protocols add fields and frame
  kinds without a version bump, because a tolerant reader is expected to skip
  them. A host that errors on an unknown `type` will break the next minor
  release — and the SDKs' own tests assert the opposite behaviour, so a
  skip-list you maintain by hand will silently drop a frame the day the protocol
  grows it. Take the known-kinds set from the schema (`FRAME_TYPES`).
- **They are 2020-12, and their `format`s are real ones.** Both documents declare
  `$schema: .../draft/2020-12/schema`, so the validator has to be pointed at that
  dialect: with ajv that is `ajv/dist/2020`, and the default export rejects the
  document outright (`no schema with key or ref "…/draft/2020-12/schema"`). The
  vocabulary is kept clean in the other direction too — `u64` and `NonZeroU32` used
  to reach the file as `"format": "uint64"`/`"uint32"`, strings no validator knows,
  which is fatal under strict settings — so `normalize_schema` drops any `format`
  JSON Schema does not register, and a test holds both committed schemas to it. The
  `type` beside a dropped format was already the constraint.
- **Branch on the version/capability, never on `codape --version`.** For the
  subprocess transport the handshake's `capabilities` map is the truth about what
  this run will send and accept. For the daemon, the **ack's** `protocol_version`
  is the truth about what it speaks — a client too new for a server is served at
  the older version, not refused.

## The minimum that works

TypeScript, subprocess:

```ts
import { CodapeRun, isApproval } from '@codape/sdk';

const run = CodapeRun.start('explain this repository', {
  cwd: '/path/to/workspace',
  onApproval: () => 'allow',
});
for await (const frame of run.frames()) {
  if (frame.type === 'assistant') process.stdout.write(textOf(frame));
}
const result = await run.result;   // exactly one per turn
```

TypeScript, daemon — including the reconnect case that makes the daemon worth
using:

```ts
import { CodapeSession } from '@codape/sdk';

// The file lives in the config home: $CLAUDE_CONFIG_DIR when set, else ~/.codape.
const session = await CodapeSession.fromStateFile(`${configHome}/daemon.pid`);
const turn = await session.query('explain this repository');
// the socket dropped; the session did not:
const back = await CodapeSession.connect({
  url, token, session: session.sessionId, version: session.protocolVersion,
});
```

Python, subprocess:

```python
from codape_sdk import CodapeRun
run = CodapeRun("explain this repository", cwd="/path/to/workspace",
                on_approval=lambda request: "allow")
for frame in run.frames():
    ...
```

Python, daemon — same transport as the TypeScript client, behind an extra because
Python ships no WebSocket client (`pip install "codape-sdk[daemon]"`; importing
`codape_sdk` without it still works, and constructing a `CodapeSession` says which
extra to install):

```python
from codape_sdk import CodapeSession

# The file lives in the config home: $CLAUDE_CONFIG_DIR when set, else ~/.codape.
session = CodapeSession.from_state_file(f"{config_home}/daemon.pid")
turn = session.query("explain this repository", on_permission=lambda p: "approved")
```

The wrappers add no protocol of their own
([`sdks/typescript`](../sdks/typescript),
[`sdks/python`](../sdks/python)); anything you can do with them you can do with
raw lines and a socket.

## Twelve things that will bite you

1. **Read the handshake first.** It is the first line of the stream and the
   daemon's first frame after the auth ack. It carries `protocol_version`,
   `session_id`, `model`, and the capability map. Decide your behaviour from it:
   a run with `mod_ui: false` will never route a button press, and a run without
   `can_use_tool` will not ask — it will simply not run the tool.
2. **Seed the config home.** Pointing `CLAUDE_CONFIG_DIR` at a directory that has
   never been initialised makes codape ask the person onboarding questions —
   **on the same stdin the control channel answers on**, so your approval answer
   disappears into a prompt and the turn ends `error_no_output`. Write
   `{"config_version": 4}` there before spawning. (This cost the SDK's own E2E a
   flake; it is a setup precondition, not a protocol rule.)
3. **Set the environment deliberately.** An ambient `ANTHROPIC_AUTH_TOKEN`
   outranks `ANTHROPIC_API_KEY`, and a `~/.codape/settings.json` from another
   provider will silently win over your intent. A harness that must hit a local
   fixture has to pass a complete environment rather than merging into the
   parent's — the SDK exposes this as `inheritEnv: false` / `inherit_env=False`.
4. **Run in the workspace you mean.** `cwd` is the sandbox root, the transcript
   root and where permission settings from the project apply. Running a benchmark
   from inside a checkout means that project's rules answer tool calls before your
   control handler is ever consulted.
5. **Answer both prompt kinds, or neither.** A turn that asks a question often
   reaches for a tool on the way back (`elicitation` → `can_use_tool`). Silence
   does not deny: it holds the turn open until a timeout or process exit. A
   surface that cannot prompt should answer `deny` / `cancel`, or refuse with an
   error response — which fails the call closed rather than running something
   nobody approved.
   And know whether prompts will arrive at all: that is the **permission mode**, not
   the capability. `can_use_tool: true` means the channel is wired, and in `plan` or
   `dont-ask` a gated tool is denied *without asking* over a perfectly wired channel,
   so an approval UI built for it waits for a frame that never comes. Read the mode
   from the handshake's `permission_mode` (subprocess) or `session_ready`'s (daemon).
   The mode comes from the settings the process resolved — which for a workspace under
   a home directory means that user's `~/.codape/settings.json`, found by walking up
   from the run's directory, and reproducible isolation does not prevent it. Pin it:
   `codape -p --permissions default`, `codape serve --permissions default`. A mode
   nobody can parse stops the process rather than quietly becoming `default`.
6. **Correlation ids are load-bearing, and spelled awkwardly on purpose.** The
   daemon's `permission_response` / `elicitation_response` / `mod_activate`
   requests use the **request's own `id` as the id of what they answer**, and
   because `WsRequestKind` is flattened into `WsRequest`, a payload field can
   never be named `id` (`mod_activate`'s button field is `pressed` for exactly
   that reason). Expect `permission_recorded` to arrive under the *prompt's* id,
   not your query's — a client that filters a turn's frames by the query id will
   silently lose its own acknowledgements.
7. **Close what you open.** A headless subprocess holds stdin open to see whether
   the host has more input, so a wrapper that leaves it open waits on a process
   that already finished: half-close stdin at the `result`. And read the child's
   stderr — unread it fills at ~64 KiB and blocks the child, which looks exactly
   like a hang. On the daemon, `close()` the socket; a session you abandoned
   survives until the idle sweep, which is the point of the design, not a leak.
8. **Sessions are not connections.** `session_id` belongs to the daemon. A
   dropped socket interrupts the running turn and leaves the session detached;
   the next auth may reattach to it. One connection per session: a second client
   asking for a live id gets `session busy`. An id you cached that no longer
   exists — or that another token opened — gets a **new** session rather than an
   error, so do not treat a different `session_id` in the ack as a failure.
   `<config home>/daemon.pid` (JSON, mode `0600` — `CLAUDE_CONFIG_DIR` when that is set,
   which every isolated run should do, else `~/.codape`) is how a local client finds
   `{address, token, version}`; a file without `version` predates versioning and
   means *unknown*, not 1.
9. **Panels are optional; the transcript is not.** `system`/`mod_panel` (or the
   daemon's `mod_panel`) are slot updates the host owns and may decline to render.
   `mod_ui` trees are transcript content. Never apply a panel update by replacing
   your whole panel set — updates are per slot, in order, precisely so one mod
   cannot erase another's.
10. **Say what you are.** Mods read `e.surface` to decide whether to draw something
    at all, and no transport can guess your identity for you. Declare it: on the
    daemon, the auth frame's `surface`; on a subprocess, `--surface` or
    `CODAPE_SURFACE`. Skip it and every `ide`-aware mod answers false forever —
    the daemon says `web`, the subprocess keeps the honest `terminal`. What you
    cannot declare either way is capabilities: they are derived from the channel
    (`interactive: true` only where a press can actually arrive, `mouse`/`images`
    false because nothing crosses), so a mod never renders an affordance your
    transport cannot deliver — and a text-only `-p` run correctly reports that it
    has no buttons to press.
11. **Distinguish "did not finish" from "finished".** `result.is_error` is false
    only for `success`. `error_no_output` means a turn produced nothing (usually a
    reasoning budget that filled with thinking — see the model-table note in
    [tb-campaign-2026-12.md](benchmarks/tb-campaign-2026-12.md));
    `error_max_output_tokens` means there was an answer and it was cut; the
    daemon's `query_done.reason` is `completed` / `interrupted` /
    `token_limit_stop` / `nothing running`. A surface that shows `query_done` as
    success will lie about truncated work.
12. **Believe a test double only when it says what it loaded.** A scripted provider
    that cannot read its script has two possible behaviours, and the one that looks
    like success is the dangerous one: an empty map still answers 200, still streams
    plausible text, and turns a wrong path into a passing suite. So
    `static-anthropic-server` refuses to start when `--responses` names a file it
    cannot read or parse (not an object, not valid JSON, a value that is not text)
    and prints what it actually loaded — `responses: 25 scripted answers from …`,
    or `built-in scenarios only` when no script was named. Ask your own harness for
    that line. The repository needed it: `sdks/python/tests/*.py` resolved its
    script as `sdks/tests/responses.json`, a path that has never existed, and both
    Python E2E suites passed for their whole life on built-in answers while the
    banner named the missing file as loaded.

## Auth

The service entry points share one token model and one startup rule, documented in
[authentication.md](authentication.md). The short version: `codape serve`, the
control plane, the bridge gateway and the teleport rendezvous all read
`CODAPE_API_KEYS`; a loopback daemon started with no key list mints a token into
`daemon.pid` (mode `0600`) so a local client still has something to present; and a
bind to any non-loopback address without keys **fails at startup** rather than
coming up open.

Two exceptions worth knowing when you wire a host, because they look like gaps and
are deliberate: `/health` takes no token and is therefore loopback-bound, and
`codape mcp serve` has no token at all — it is a stdio process whose exposure
control is the permission model (tools the checker would ask about are not
advertised). Neither should be reached over a network without something in front
that does authenticate.

## The conformance vectors

Both SDK fixtures replay one file —
[`sdks/conformance/stream-json-v1.json`](../sdks/conformance/stream-json-v1.json) —
which spells out what the agent writes (including the junk lines and the duplicate
`result`), what a correct host writes back, and what a reader must yield after the
tolerant-reader rules. It is data, so CI checks it independently:
`scripts/check-conformance-vectors.py` re-implements the rules, validates every frame
kind against `schemas/protocol-v1.json`, and refuses a vector that answers a request id
nothing asked or presses a button no tree contains.

If you are writing a host, this file is the cheapest place to start: point your reader
at it and assert the `expect` block, and you have tested the rules above without
building a provider or a codape binary. Both `fake-agent` scripts show how to replay it.

## Observing your own traffic

Validating what the agent sends is half the job; a host that wants to assert what *it*
sends — or to record a session for replay — needs the outbound side too, and a wrapper
that parses everything on your behalf can leave you unable to see it. Both SDKs expose
one hook per transport for exactly that:

```ts
const run = new CodapeRun({ onRaw: (dir, line) => trace.push([dir, line]) }, prompt);
const session = await CodapeSession.connect({ url, token, onRaw: (dir, frame) => … });
```

```python
run = CodapeRun(prompt, on_raw=lambda direction, line: trace.append((direction, line)))
session = CodapeSession(url=url, token=token, on_raw=lambda direction, frame: …)
```

Each gets every frame in order — `'out'` for what the client wrote, `'in'` for what
arrived — *before* the tolerant-reader rules run, so the discarded cases are visible:
a line that is not a frame, an object with no `type`, a kind from a later version. The
payload differs by transport on purpose: a line for the stream (where the interesting
cases are lines), a decoded frame for the socket (where one message is one frame).

The hook exists because of two frames that were otherwise unreachable: the daemon's auth
**ack**, which the client consumed during connect and never recorded, and its auth
**refusal**, which arrived and then vanished with the rejected promise. A host told to
"validate every frame" could not validate the two frames that decide whether it has a
session at all, and the only way to see them was to patch the client's privates.

## Testing a surface

The repository's own suites are the pattern to copy, because both transports are
testable without a provider:

- **A scripted peer.** `sdks/typescript/test/fake-agent.mjs` and
  `sdks/python/tests/fake_agent.py` emit the frame shapes on purpose — including
  non-JSON lines, an object with no `type`, a frame kind from a future version and
  a duplicate `result` — and echo back what the host writes, so the reader rules
  and the answering rules are asserted without a binary.
- **The real binary, offline.** `cargo build -p codape-cli --bins` then point the
  E2E at `target/debug/codape` plus `target/debug/static-anthropic-server`, a
  local Anthropic-compatible fixture, with a throwaway config home and workspace.
  No network, no credentials. `CODAPE_SDK_REQUIRE_E2E=1` makes a missing binary a
  failure instead of a skip — write your CI that way, or the suite goes green by
  not running.

  Driving the fixture yourself, if you want a provider of your own to behave the
  same way: `--port 0` picks a port and prints `listening on <addr>`; `--responses
  <file>` is a keyword→text map and it **refuses to start** if that file cannot be
  read or parsed (a silent fallback to built-in answers is how a suite passes while
  testing nothing); `--record <path>` appends each request body so you can see what
  the binary actually sent. Sync on the `responses: N scripted answers from …` line,
  which prints *before* the bind announcement, so it is already in the log by the
  moment you have a port.

  The prompt keywords that produce control frames are matched in one ordered chain in
  `crates/cli/src/bin/static_anthropic_server.rs` — read it with
  `grep -n 'p.contains("' crates/cli/src/bin/static_anthropic_server.rs`. It is
  deliberately not transcribed here: a copied table is a second source that goes stale
  the first time a trigger is added, and a stale table about a test fixture is worse
  than none. What is verified by experiment: `run a command with sudo` answers with a
  `Bash` `tool_use` (so the agent emits `can_use_tool`), `elicit a choice` answers with
  a short question (so the agent elicits), and `simulate error please` returns HTTP 500.
- **The daemon path end-to-end.** Start `codape serve --port 0`, read the address
  and token out of the state file (this also tests discovery), then assert the
  ack's version, a served query, a permission answer recorded, a reattach, a
  resumed transcript and a mod button press. `sdks/typescript/test/daemon.test.ts`
  does all seven.

## What this repository will not give you

- No first-party web, desktop or editor UI. The `UiSurface` implementations are
  terminal-only; `SurfaceId::IDE`/`DESKTOP`/`WEB` are reserved names for hosts
  (see [surfaces.md](surfaces.md)).
- No published SDK packages. Both wrappers are `private` in their manifests and
  live here as the reference implementation and the drift test for the protocol.
- No TLS termination in the daemon. `codape serve` accepts plain `ws://` only; it
  expects a reverse proxy or a tunnel when it is not loopback. (`wss://` is real
  on the *client* side — the bridge dials it with `connect_async_tls_with_config`
  and webpki roots, see [bridge.md](bridge.md) — which is why the phrase appears
  in [server-protocol.md](server-protocol.md): it describes a daemon reached
  through a TLS-terminating proxy, not something this build terminates itself.)
- No protocol of your own. If a frame you want is not in a schema, that is a
  change to make here — with the versioning rules applied — not something to
  negotiate out of band.
