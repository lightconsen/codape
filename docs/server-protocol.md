# Server Protocol — WebSocket JSON Protocol

Codape daemon server communicates over WebSocket using a structured JSON protocol.

## Connection

1. Connect to `ws://host:port`. The daemon terminates no TLS of its own: a
   `wss://` URL means a proxy or tunnel is doing that work, and the daemon still
   sees plain WebSocket on its side.
2. First message must be authentication: `{"token": "your-api-key"}`.
3. The server answers with `{"session_id": "sess_N", "protocol_version": 1}`, or
   `{"error": "..."}`.
4. After the ack, the server sends an `event: "session_ready"` message, naming the
   permission mode the session runs under (see below): it decides whether a
   `permission_request` can ever arrive on this socket.

The auth frame takes three optional fields beyond the token, and a client
written before any of them existed still gets exactly what it got then:

```json
{"token": "key", "role": "bridge", "session_id": "sess_4", "surface": "ide", "version": 1}
```

- A first message that is not JSON at all is read as a raw token.
- `session_id` asks to **reattach** to a live session instead of being issued a
  new one — see *Sessions outlive connections*.
- `surface` declares **what kind of host this is** (`ide`, `desktop`, `web`, or the
  host's own name), so a mod's `e.surface` check can be true for a session it never
  rendered. Capabilities are not declarable: the daemon reports
  `{interactive: true, mouse: false, images: false}` because that is what this
  socket carries, whatever is on the other end. An unusable id falls back to `web`
  with a log line rather than failing auth. See
  [surfaces.md](surfaces.md#identity-over-the-protocol).
- `version` declares the protocol the client speaks. The server answers with the
  version actually in force, so a client learns what it is on before it sends a
  request it would otherwise have to guess at.

### Versioning

`protocol_version` is the daemon's own number, independent of the stream-json
`protocol_version` in [agent-protocol.md](agent-protocol.md): the two surfaces
change for different reasons. It is bumped only for a change an attached client
cannot ignore — a removed or retyped field, a changed meaning of a `type`, or a
new frame the client must *answer*. Adding an optional field, or a response kind
a tolerant reader skips, does not bump it.

Negotiation is MCP-style: the server honors a version it supports and otherwise
answers with its own. A client too new for the server is served, not refused —
it is told which version is in force and decides what it can do with that. A
server that answers `1` to a client that asked for `2` is a server that does not
implement the `2` frames, which is why the ack, not the request, is the fact a
client branches on.

The same number is recorded in the daemon state file
(`<config home>/daemon.pid` — JSON, mode `0600`; `<config home>` is `$CLAUDE_CONFIG_DIR`
when that variable is set and `~/.codape` otherwise, so a daemon started for an isolated
run writes its file *there*, not under the home directory) as `version`, so a client can
choose its framing before it opens a socket. A state file without the field
predates versioning: treat that as *unknown*, not as version 1 — a daemon from
before this field has no `list_sessions`, and a client that assumed would wait
for a reply that never arrives.

### Sessions outlive connections

A session belongs to the daemon, not to the socket that opened it. When a
connection drops, the session is **detached**: its conversation and engine stay
until the idle sweep ends it, and a running query is interrupted (nothing is
left watching its frames). A reconnect authenticates with the id it had:

```json
{"token": "key", "session_id": "sess_4"}
```

Three outcomes, and only three:

| Result | When |
|---|---|
| the ack names the same `session_id` | the session is live and detached, and the token is the one that opened it |
| `{"error": "session busy"}` | another client holds it — v1 serves one connection per session, because two viewers of one engine each see half of it |
| the ack names a **new** id | the id is gone, or the token is not the one that opened it |

The last row is deliberate: a client's cached id from a session the sweep already
took must not wedge its reconnect, so an unknown id starts fresh rather than
erroring. A session id is not a credential — a client holding a different valid
key is told the same "unknown" as one that guessed — and a reconnect never widens
the role the session opened with.

### Session role

The authentication message may name the role the session opens as:

```json
{"token": "your-api-key", "role": "bridge"}
```

| Role | Command surface |
|------|-----------------|
| `remote` (default) | read-only shell commands only |
| `bridge` | read-only plus limited filesystem writes |

The role decides what `command` requests (below) can resolve to. It is a
statement by the client, not a credential: it narrows what the session may do,
never widens it, so a client that asks for `remote` gets no less than it
would have anyway.

## Client → Server Requests

Every request has an `id` (string) for correlation and a `type` field:

### Query
```json
{"id": "req_1", "type": "query", "content": "Hello, how are you?"}
```

### Interrupt
```json
{"id": "req_2", "type": "interrupt"}
```

### Ping
```json
{"id": "req_3", "type": "ping"}
```

### Command
```json
{"id": "req_4", "type": "command", "line": "ls -la"}
```

`line` is what the client typed. A line starting with `/` is a slash command
and is resolved against the command registry's availability matrix for the
session's role; anything else is a shell command and is resolved against the
role's command whitelist (read-only for `remote`, read-only plus limited
writes for `bridge`). A command that is not on the role's whitelist does not
resolve: the server answers `command_not_allowed` and the caller has nothing
to run.

The server enforces the whitelist; it does not run the command. Execution
belongs to the session's own tool executor, which the daemon does not own.

### List Sessions
```json
{"id": "l1", "type": "list_sessions"}
```

### Resume Session
```json
{"id": "r1", "type": "resume_session", "transcript_id": "2f1c..."}
```

`transcript_id` must be one `list_sessions` reported: it is checked as a path
segment before anything is read, and it is read only from the daemon's own
workspace.

### Mod Activate
```json
{"id": "p1", "type": "mod_activate", "pressed": "show-details"}
```

Presses a button a `mod_ui` frame drew. The field is `pressed`, not `id`,
because the request envelope already owns `id` for correlation. Like the
stream-json `mod_action` frame this answers no request — the tree that showed the
button was pushed earlier, and what the mod returns is pushed back the same way.

### Permission Response

```json
{"id": "perm_7", "type": "permission_response", "decision": "approved"}
```

Answers the `permission_request` whose `request_id` is `perm_7` — **the
request's own `id` is the request id it answers.** `decision` is one of
`approved`, `approve_session`, `denied`. The turn stays paused until this
arrives: a client that cannot prompt should answer `denied` rather than staying
silent, and a client that disconnects has its pending prompts denied.

The answer is delivered, not obeyed — the engine still decides what the call
becomes. The server answers with `permission_recorded` when it reached the
prompt it named, and with a `no_pending_request` error when no prompt is waiting
under that id.

### Elicitation Response

```json
{"id": "elic_3", "type": "elicitation_response",
 "selected": ["staging"], "other_text": null, "cancel": false}
```

Answers the `elicitation_request` whose `request_id` is `elic_3` — again, **the
request's own `id` is the request id it answers**. `selected` carries the option
labels the person chose (one per question `header`, in `questions`); `other_text`
is what they typed instead. `cancel: true` declines, and the turn proceeds with
the question unanswered — a question nobody answered is not a refusal.

A session started by the daemon does install an elicitation handler, so the
engine's questions reach the client. A session with no elicitation channel (the
engine never asks it anything) answers `no_pending_request`.

## Server → Client Responses

Every response echoes the request `id` and includes a `type` field:

### Query OK (full response)
```json
{"id": "req_1", "type": "query_ok", "content": "I'm doing well, thanks!"}
```

### Query Done (after interrupt)
```json
{"id": "req_2", "type": "query_done", "reason": "interrupted"}
```

`reason` says how the turn finished — `completed`, `interrupted`,
`token_limit_stop`, `nothing running`. A truncated or interrupted answer is not
the same as a finished one, so a client should not treat `query_done` alone as
success.

### Stream Chunk
```json
{"id": "req_1", "type": "stream_chunk", "chunk": "I'm doing "}
```

### Tool Call Start / End
```json
{"id": "req_1", "type": "tool_call_start", "call_id": "tc_1", "name": "Read", "summary": "Reading src/lib.rs..."}
{"id": "req_1", "type": "tool_call_end", "call_id": "tc_1", "result": {"tool_call_id": "tc_1", "output": "...", "is_error": false}}
```

These arrive during the query that requested the tool, correlated by `call_id`.
Without them a client can only show that the model said something, not that it
ran a command.

### Permission Request
```json
{"id": "req_1", "type": "permission_request", "request_id": "perm_7",
 "tool": "Bash", "args": {"command": "rm -rf build"}, "reason": "...",
 "allow_session": true}
```

The `id` is the query the prompt belongs to; `request_id` is what a
`permission_response` has to name. What shapes hold the call is the tool's own
decision: a session with a confirmation channel never reaches the
scheduler's `Ask` branch, so this frame is the only source of prompts.

### Elicitation Request
```json
{"id": "req_1", "type": "elicitation_request", "request_id": "elic_3",
 "questions": [{"question": "Which environment?", "header": "env",
                "options": [{"label": "staging", "description": ""}],
                "multi_select": false}]}
```

The turn is paused until `elicitation_response` arrives with `request_id`.
`questions` is the same shape the stream-json control channel carries; a client
that speaks both can render one component. `notification` is advisory and carries
no `id` — the recorded answers are confirmed this way rather than with a frame of
their own.

### Permission Recorded
```json
{"id": "perm_7", "type": "permission_recorded", "decision": "approved"}
```

The answer reached the prompt it named. It does not mean the call was allowed —
only that the engine heard the decision.

### Pong
```json
{"id": "req_3", "type": "pong"}
```

### Command Resolved
```json
{"id": "req_4", "type": "command_resolved", "command": "ls -la", "description": "allowed by the command whitelist"}
```

### Session List
```json
{"id": "l1", "type": "session_list",
 "sessions": [{"id": "sess_4", "attached": true, "role": "remote"}],
 "resumable": [{"id": "2f1c...", "title": "Fix the flaky test", "age_secs": 340}]}
```

`sessions` are the live ones the daemon holds, each with whether a client
currently holds its connection slot — that is what a surface needs to decide
between reattaching and resuming. `resumable` are transcripts in the daemon's
workspace that `resume_session` accepts, newest first. A daemon started without a
workspace (the `serve` subcommand always has one: the directory it was started
in) reports an empty `resumable`.

### Session Resumed
```json
{"id": "r1", "type": "session_resumed", "session_id": "sess_9", "transcript_id": "2f1c..."}
```

The transcript became a new session. It starts **detached**, so the client that
asked for it attaches with that `session_id` on a fresh connection; its first
query carries the transcript's conversation.

### Mod UI / Mod Panel
```json
{"id": "q1", "type": "mod_ui", "elements": [{"type":"box","title":"Build","children":[
  {"type":"text","text":"4 checks failed","style":"error"},
  {"type":"button","label":"Show details","id":"build-details"}]}]}
{"id": "q1", "type": "mod_panel", "updates": [{"op":"set","slot":"status",
  "elements":[{"type":"text","text":"watching 3 files","style":"dim"}]}]}
```

The element tree is the same shape the stream-json `system`/`mod_ui` frame
carries, so one renderer serves both surfaces. These arrive during the query
that fired the hook, and again as the answer to a press.

### Mod Recorded
```json
{"id": "p1", "type": "mod_recorded", "pressed": "show-details"}
```

The press reached the mod runtime. What the handler drew follows as `mod_ui` /
`mod_panel` frames; a handler that drew nothing produces no further frame, which
is why this ack exists.

### Error
```json
{"id": "req_X", "type": "error", "code": "parse_error", "message": "invalid JSON request: ..."}
```

### Rate Limited (event, no id)
```json
{"event": "rate_limited"}
```

## Server → Client Events

Events are unsolicited messages (not correlated to a request):

### Session Ready
```json
{"event": "session_ready", "session_id": "sess_1", "permission_mode": "default"}
```

### Session Closed
```json
{"event": "session_closed", "reason": "idle timeout"}
```

Defined but not emitted in v1: the idle sweep ends sessions from the daemon's
side, and a client learns a session is gone when its id no longer attaches, not
from a frame.

### Idle Warning
```json
{"event": "idle_warning", "message": "Session will expire in 60s"}
```

## Error Codes

| Code | Description |
|------|-------------|
| `parse_error` | Invalid JSON or missing required fields |
| `rate_limited` | Too many messages per minute |
| `auth_required` | First message was not authentication |
| `auth_timeout` | Authentication message timed out |
| `invalid_token` | API key not recognized |
| `max_sessions` | Server at capacity |
| `no_engine` | Query sent to a server started without an engine |
| `query_failed` | The engine could not finish the query |
| `empty_command` | A `command` request with nothing in `line` |
| `command_not_allowed` | The command is not on the session role's whitelist |
| `no_pending_request` | A `permission_response` or `elicitation_response` that names nothing waiting — no channel, or the wrong id |
| `invalid_session_id` | A `resume_session` whose `transcript_id` is not a safe path segment |
| `no_workspace` | `resume_session` on a daemon started without a workspace |
| `not_resumable` | No transcript with that id in the daemon's workspace |
| `no_session` | The requesting session is gone |
| `no_mods` | A `mod_activate` on a session that loaded no mods, so no handler exists to wake |
| `mod_not_answered` | The mod runtime did not answer the press within its hook budget (the worker was busy, or the timeout breaker tripped) |

Authentication failures are not `WsResponse` error frames: the server sends
`{"error": "…", "code": "…"}` and closes the connection. Branch on `code`, not on
`error` — the prose is for a log, the code is the contract:

| `code` | `error` | What a client should do |
|---|---|---|
| `session_busy` | `session busy` | Retry later, or open a session of its own: the id is real and someone else holds it |
| `unauthorized` | `invalid API key` | Stop; the credential is wrong |
| `empty_api_key` | `empty API key` | Stop; the client sent no token |
| `max_sessions` | `max sessions reached` | Back off; the daemon is full |
| `unconfigured` | `server has no API keys configured; …` | Stop; the operator has to configure it |

Before the code field, all five arrived as one undifferentiated refusal, and an SDK
could only label it `auth` — which meant reconnecting on a busy session took matching
English out of an error message.

That reply, and the ack above it, used to be assembled with `format!`, which put them
outside the schema below — so a host doing the thing the schema exists for, validating
every frame it receives, failed on the very first frame of every connection: the one
that tells it which protocol version is in force. They are typed frames now
(`WsAck`, `WsAuthRejected`), serialized like everything else, and a test asserts the
bytes on the socket deserialize back into them.

## Schema and its guard

[`schemas/daemon-ws-v1.json`](../schemas/daemon-ws-v1.json) is a JSON Schema
(2020-12) for the frames of a connection — the auth frame, the two pre-session
replies (`WsAck`, `WsAuthRejected`), then requests, responses and events —
generated from the wire types:

```sh
cargo run -p codape-server --bin codape-daemon-schema > schemas/daemon-ws-v1.json
```

It is never hand-edited. `cargo test -p codape-server --lib` compares it byte for
byte against the code, and CI's *Protocol schema* job
(`scripts/check-protocol-schema.py`) regenerates both committed schemas. When the
guard fires, regenerate and review the diff: an additive field is a normal diff,
anything a tolerant reader cannot skip is a version bump and belongs with a
section in this file.

## Client

[`sdks/typescript`](../sdks/typescript) ships `CodapeSession`, a zero-dependency
client for this protocol (its frames are generated from
[`schemas/daemon-ws-v1.json`](../schemas/daemon-ws-v1.json), and its tests drive
a real `codape serve`). Nothing in that client adds a message this file does not
describe.

## Discovery

`codape serve` records where it is, so a local surface does not have to be told
the port (which `--port 0` chooses at bind time):

```sh
codape serve-status        # PID, address, and the protocol version in force
```

The file behind that is `<config home>/daemon.pid` — JSON with `pid`, `address`,
`token` (only when the daemon minted one for loopback use) and `version`, created
mode `0600` because it can hold a credential. An editor reads the same fields.


## Mods on a served session

`codape serve` loads in-process JavaScript mods on the same opt-in the CLI uses
(`CODAPE_MODS`, `CODAPE_MODS_DIR`), and a served session reports its surface to
them as `web` with `interactive: true, mouse: false, images: false` — a press
crosses the socket, a pointer event and an image do not. Settings-file hooks are
still not run by a served session; that gap is about the hook source, not about
mods.

A press routed to a busy worker is a real case: the runtime answers within the
mod's hook budget and reports `mod_not_answered` past it, exactly as the terminal
would for a button pressed mid-turn. A client that wants a repaint it can rely on
presses after `query_done`.

## Health Endpoint

If `health_port` is configured, an HTTP server runs on that port:

```
GET /health
```

Response:
```json
{"status": "ok", "version": "0.1.0", "sessions": 3}
```

## TypeScript Types

```typescript
interface WsRequest {
  id: string;
  type:
    | "query"
    | "list_sessions"
    | "resume_session"
    | "interrupt"
    | "ping"
    | "command"
    | "permission_response"
    | "elicitation_response"
    | "mod_activate";
  content?: string;
  line?: string;
  transcript_id?: string;
  decision?: "approved" | "approve_session" | "denied";
  selected?: string[];
  other_text?: string | null;
  cancel?: boolean;
  pressed?: string;
  response?: string;
}

interface WsAuth {
  token: string;
  role?: "remote" | "bridge";
  session_id?: string;
  surface?: string;
  version?: number;
}

/** The auth ack: the session this connection is on, and the wire in force. */
interface WsAck {
  session_id: string;
  protocol_version: number;
}

/** A refused auth, with the reason as data rather than as prose in a socket error. */
interface WsAuthRejected {
  error: string;
}

interface WsResponse {
  id: string;
  type:
    | "query_ok"
    | "session_list"
    | "session_resumed"
    | "stream_chunk"
    | "query_done"
    | "tool_call_start"
    | "tool_call_end"
    | "permission_request"
    | "permission_recorded"
    | "elicitation_request"
    | "mod_ui"
    | "mod_panel"
    | "mod_recorded"
    | "notification"
    | "pong"
    | "command_resolved"
    | "error";
  content?: string;
  chunk?: string;
  reason?: string;
  call_id?: string;
  name?: string;
  summary?: string;
  result?: { tool_call_id: string; output: string; is_error: boolean };
  request_id?: string;
  questions?: { question: string; header: string; options: { label: string; description: string }[]; multi_select: boolean }[];
  sessions?: { id: string; attached: boolean; role: "remote" | "bridge" }[];
  resumable?: { id: string; title?: string | null; age_secs: number }[];
  transcript_id?: string;
  protocol_version?: number;
  pressed?: string;
  elements?: unknown[];
  updates?: unknown[];
  tool?: string;
  args?: unknown;
  allow_session?: boolean;
  decision?: "approved" | "approve_session" | "denied";
  message?: string;
  command?: string;
  description?: string;
  code?: string;
}

interface WsEvent {
  event: "session_ready" | "session_closed" | "idle_warning" | "rate_limited";
  // `session_ready` also carries `session_id`, and `permission_mode` when the daemon
  // was started with one (`codape serve --permissions <MODE>`). Under `plan` or
  // `dont-ask` a gated tool is denied without asking, so this is the only way a host
  // learns its approval UI will sit idle on a channel that is otherwise wired.
  session_id?: string;
  reason?: string;
  message?: string;
}
```

## Example Client (Python)

```python
import asyncio
import json
import websockets

async def main():
    async with websockets.connect("ws://localhost:8080") as ws:
        # Authenticate; the ack names the session and the protocol in force.
        await ws.send(json.dumps({"token": "my-api-key", "version": 1}))
        resp = json.loads(await ws.recv())
        print(f"Session: {resp['session_id']} (protocol {resp['protocol_version']})")

        # Wait for session_ready
        ready = json.loads(await ws.recv())
        print(f"Ready: {ready}")

        # Send a query
        await ws.send(json.dumps({
            "id": "q1",
            "type": "query",
            "content": "Hello!"
        }))
        resp = json.loads(await ws.recv())
        print(f"Response: {resp}")

asyncio.run(main())
```
