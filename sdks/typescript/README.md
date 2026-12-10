# @codape/sdk (TypeScript)

A thin wrapper over [the agent protocol](../../docs/agent-protocol.md). It adds
no wire behavior: every frame it sends and reads is described by
[`schemas/protocol-v1.json`](../../schemas/protocol-v1.json), and the types come
from that file rather than from a hand copy.

The package runs on Node's native TypeScript (`node --test`, Node ≥ 22.18), so
there is no build step and no runtime dependency. `npm run typecheck` is the
only place `tsc` runs.

## A turn, end to end

```ts
import { CodapeRun, isApproval, textOf } from '@codape/sdk';

const run = CodapeRun.start('explain this repository', {
  cwd: '/path/to/workspace',
  // A tool call the permission engine wants a person for. Omit the handler and
  // the run waits instead of deciding for you.
  onApproval: (request) => (isApproval(request) ? 'allow' : 'deny'),
});

for await (const frame of run.frames()) {
  if (frame.type === 'assistant') process.stdout.write(textOf(frame));
  if (frame.type === 'system' && frame.subtype === 'mod_ui') console.log(frame.elements);
}

const result = await run.result;
console.log(result?.subtype, result?.is_error, await run.exit);
```

## What the wrapper guarantees

- **Tolerant reading.** A line that is not JSON, not an object, has no `type`,
  or names a frame kind this version does not model is skipped. Both protocols
  add frames without a version bump, so an old host must keep working against a
  new agent.
- **One turn, one end.** The agent promises exactly one `result` per turn; a
  second is dropped rather than forwarded, so a host cannot end a turn twice.
- **Stdin closes at the result.** A headless run holds its stdin open to see
  whether the host has more input, which means a wrapper that leaves the pipe
  open waits for a process that is already done.
- **A host that cannot answer says so.** A handler that throws sends
  `{"subtype":"error", …}`, and the agent fails that tool call closed rather
  than running something nobody approved.

## The control channel

| Capability | Sent | Answered |
|---|---|---|
| `can_use_tool` | `control_request` (`subtype: can_use_tool`) | `answer()`, or `onApproval` automatically |
| `elicitation` | `control_request` (`subtype: elicitation`) | `answer()`, or `onElicitation` automatically |
| `mod_ui` | `system`/`mod_ui` and `mod_panel` frames | `press(buttonId)` — no reply; the mod's answer arrives as more frames |

Check `run.handshake` before relying on any of them: a capability key missing
from the handshake means this run will not accept what the key describes.

## Regenerating the types

The `*.generated.ts` files are output, not source:

```sh
python3 scripts/gen-sdk-types.py           # from the committed schemas
python3 scripts/gen-sdk-types.py --check   # what CI runs to catch drift
```

The schemas themselves are generated from the Rust types — see
`scripts/check-protocol-schema.py`. A protocol change therefore lands as: edit
the Rust type, regenerate the schema, regenerate these types, review the diff.

## Spawning the binary

Two things the wrapper cannot do for a host:

- **Seed the config home.** `CLAUDE_CONFIG_DIR` pointing at a directory that has
  never been initialised makes codape ask the person onboarding questions — on
  the same stdin this wrapper answers control requests with, so a piped answer
  disappears into a prompt and the turn ends `error_during_execution`. Write
  `{"config_version": 4}` there first (the E2E tests and the Rust suites do).
- **Set the provider deliberately.** `CodapeRun` merges `env` over the inherited
  environment by default. Pass `inheritEnv: false` with an explicit
  `PATH`/`HOME`/`ANTHROPIC_*` set whenever the run must not reach a real
  endpoint: an ambient `ANTHROPIC_AUTH_TOKEN` outranks `ANTHROPIC_API_KEY`, and
  a test that meant to talk to a local fixture would otherwise spend a real
  account instead.

## Tests

The test script passes `test/*.test.ts` rather than `test/`: Node 22 treats a
directory argument as a module to load (`Cannot find module .../test`) while Node
24+ walks it, and CI runs the oldest version this package claims to support.

```sh
npm test                      # the wrapper against a scripted agent
cargo build -p codape-cli --bins
CODAPE_BIN=../../target/debug/codape \
CODAPE_STATIC_BIN=../../target/debug/static-anthropic-server \
CODAPE_SDK_REQUIRE_E2E=1 npm test   # plus the real binary, no network
```

`test/e2e.test.ts` drives the built `codape` against the repository's static
Anthropic-compatible provider, in a throwaway workspace and config home — the
same isolation the Rust control-channel suites use, because a project's own
permission settings would answer the tool call before the control channel is
ever consulted. With `CODAPE_SDK_REQUIRE_E2E=1` a missing binary fails the run
instead of skipping it, so CI cannot go green by not testing.

## Not here yet

The daemon WebSocket frames are typed (`daemon.generated.ts`, from
`schemas/daemon-ws-v1.json`) but no socket client ships with this package; a
daemon host type-checks against the contract today and gets the client in the
next step of the interface program.
