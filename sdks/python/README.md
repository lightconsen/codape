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

`codape_sdk.daemon_generated` (from
[`schemas/daemon-ws-v1.json`](../../schemas/daemon-ws-v1.json)) is committed for
the same reason the TypeScript package carries it, but there is **no Python
daemon client yet**: the WebSocket transport needs a third-party dependency, and
this package does not pull one in to half-build a client. The TypeScript SDK
(`sdks/typescript`) has both transports.

## Tests

```sh
python3 sdks/python/tests/test_run.py                 # wrapper vs a scripted agent
cargo build -p codape-cli --bins
CODAPE_BIN=target/debug/codape \
CODAPE_STATIC_BIN=target/debug/static-anthropic-server \
CODAPE_SDK_REQUIRE_E2E=1 python3 sdks/python/tests/test_e2e.py   # real binary, no network
```

`CODAPE_SDK_REQUIRE_E2E=1` (what CI sets) turns a missing binary into a failure
instead of a skip, so the suite cannot go green by not running.
