# codape-sdk (Python)

A thin wrapper over [the agent protocol](../../docs/agent-protocol.md). Every
frame it reads or writes is described by
[`schemas/protocol-v1.json`](../../schemas/protocol-v1.json); the types in
`codape_sdk/protocol_generated.py` are generated from that file by
`scripts/gen-sdk-types.py`, so they cannot drift from the wire.

Standard library only, and no build step: the package is plain typed Python 3.11+.

```python
from codape_sdk import CodapeRun

run = CodapeRun("explain this repository", cwd="/path/to/workspace")
for frame in run.frames():
    if frame["type"] == "assistant":
        print(CodapeRun.text_of(frame))
    elif frame["type"] == "system" and frame.get("subtype") == "mod_ui":
        run.press("show-details")          # a mod's button, over the same stdin

print(run.result["subtype"], run.result["is_error"])
```

Approvals and questions are answered as they arrive when handlers are given:

```python
run = CodapeRun(
    "run the tests",
    on_approval=lambda request: "allow" if request["request"]["tool_name"] == "Read" else "deny",
    on_elicitation=lambda request: {
        "behavior": "respond",
        "answers": [{"header": request["request"]["questions"][0]["header"], "selected": ["Continue"]}],
    },
)
```

Without a handler the request still appears in the stream and the turn waits —
that is the documented behaviour, not a hang. A handler that raises is answered
with an `error` response, which makes the agent fail that tool call closed rather
than run something nobody approved.

## What the wrapper guarantees

- **Tolerant reading.** A line that is not JSON, not an object, has no `type`, or
  names a frame kind the schema does not carry is skipped, never raised. The set
  of known kinds (`FRAME_TYPES`) is generated from the schema rather than curated
  here, so a frame kind added to the protocol cannot be silently dropped by a
  stale list in the SDK.
- **One turn, one end.** The agent guarantees a single `result` per turn; a second
  is dropped, because forwarding it would let a caller end a turn twice.
- **stdin closes at the result.** A headless run holds its stdin open to see
  whether the host has more input, so a wrapper that leaves the pipe open waits
  for a process that already finished.
- **stderr is drained.** Unread, it fills at ~64 KiB and blocks the child — a hang
  that looks like nothing else. The tail is kept on `run.stderr_text`.

## Setup a host has to get right
- **Say what your surface is.** Add `--surface ide` (or set `CODAPE_SURFACE`) in the
  child's arguments so a mod's `e.surface` check is true. Capabilities are derived by
  the run, not declared by the host.

- **Seed the config home.** Pointing `CLAUDE_CONFIG_DIR` at a directory that has
  never been initialised makes codape ask onboarding questions — on the same
  stdin this wrapper answers control requests with. Write
  `{"config_version": 4}` there first.
- **Choose the environment explicitly.** `env` is merged over the inherited
  process environment unless `inherit_env=False`. An ambient
  `ANTHROPIC_AUTH_TOKEN` outranks `ANTHROPIC_API_KEY`, so a run aimed at a local
  fixture can otherwise reach a real account and spend real money.
- **Run in the workspace you mean.** `cwd` is both the tool sandbox root and where
  transcripts land; running from a checkout means that project's permission
  settings answer tool calls before the control channel is consulted.

## Types

`codape_sdk.protocol_generated` mirrors the stream-json contract as `TypedDict`s;
an internally tagged enum becomes one `TypedDict` per arm plus a union alias, so
narrowing on `frame["type"]` gives the right keys:

```python
from codape_sdk.daemon_generated import WsResponse  # union of WsResponseQueryOk | WsResponse…
```

### The daemon transport

`codape_sdk.daemon.CodapeSession` speaks `codape serve` over its WebSocket — the
same contract as the TypeScript client, generated from
[`schemas/daemon-ws-v1.json`](../../schemas/daemon-ws-v1.json). Python has no
WebSocket in its standard library, so this lives behind an extra:

```sh
pip install "codape-sdk[daemon]"        # pulls websockets>=13
```

`codape_sdk` still imports without it; constructing a `CodapeSession` then raises
a `RuntimeError` naming the extra, rather than failing at `import`.

```python
from codape_sdk import CodapeSession, DaemonError

# Find the daemon the way an editor does: the state file records the bound
# address (chosen at bind time), the local token, and the protocol version. It
# lives at `<config home>/daemon.pid` — `$CLAUDE_CONFIG_DIR/daemon.pid` when that
# variable points the config elsewhere (what an isolated run does), and
# `~/.codape/daemon.pid` only when it does not.
#
# Handlers are constructor options, not per-call ones: `query()` takes only
# `(prompt, on_frame)`, so passing `on_permission` to it raises TypeError.
session = CodapeSession.from_state_file(
    f"{config_home}/daemon.pid",
    on_permission=lambda prompt: "denied",       # answered as the prompt arrives
)
print(session.session_id, session.protocol_version)

turn = session.query("run the tests")
print(turn["answer"], turn["reason"])

# Sessions outlive their socket; a second client while one holds it is refused.
again = CodapeSession(url=session_url, token=token, session=session.session_id)
print(again.sessions()["resumable"])            # transcripts it can resume
resumed = again.resume("transcript_1")          # detached until someone attaches

session.press("show-details")                   # a mod's button; nothing is awaited
recorded = session.wait_for(lambda f: CodapeSession.kind_of(f) == "mod_recorded")
```

One call in flight per session — that is the shape of a synchronous client, not a
limit of the wire: `query()` reads until its `query_done`, answering prompts as
they arrive, so a second concurrent call would be competing for the same socket's
frames. A product with several sessions opens several sessions, which is also what
the daemon expects (one connection per session).

Every failure the daemon reports arrives as `DaemonError`, including an
unreachable address (`code="unreachable"`), a refused auth (`code="auth"`), and an
`error` frame (`code` is the protocol's own: `no_mods`, `not_resumable`,
`no_workspace`, `session busy`…).

## Tests
The reader rules come from the shared vectors at
`sdks/conformance/stream-json-v1.json`, the same file the TypeScript suite replays —
one definition of a correct reader, checked by
`python3 scripts/check-conformance-vectors.py`.

```sh
python3 sdks/python/tests/test_run.py                 # wrapper vs a scripted agent
cargo build -p codape-cli --bins
CODAPE_BIN=target/debug/codape \
CODAPE_STATIC_BIN=target/debug/static-anthropic-server \
CODAPE_SDK_REQUIRE_E2E=1 python3 sdks/python/tests/test_e2e.py   # real binary, no network
```

`CODAPE_SDK_REQUIRE_E2E=1` (what CI sets) turns a missing binary into a failure
instead of a skip, so the suite cannot go green by not running.

### Observing the wire

`on_raw(direction, frame)` reports every frame in order — `"out"` for what the client
wrote, `"in"` for what arrived — including the auth ack and a refusal, which the client
consumes during connect and does not keep in `frames`. Use it to validate your own
traffic or to record a session.
