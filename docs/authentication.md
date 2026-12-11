# Authentication

Two different questions get confused in this codebase, so they get two names here:

- **Provider credentials** — what `codape` presents to a model endpoint
  (`ANTHROPIC_API_KEY`, `CODAPE_API_KEY`, `api_key` in settings, `keyring://`).
  Covered in [config.md](config.md); this file only notes the traps that affect a
  remote host.
- **Service tokens** — what a *client* presents to a `codape` service that is
  listening on a port (`CODAPE_API_KEYS`, plural). Everything below.

A session daemon, a control plane, a bridge gateway and a teleport rendezvous are
all "services". They share one implementation,
[`ServiceAuth`](../crates/server/src/auth.rs), so one variable configures them
all and one rule decides whether a service may start at all.

## The rule

```
a service that binds anywhere but loopback must have a token configured,
or it refuses to start.
```

[`ensure_exposure_is_authenticated`](../crates/server/src/auth.rs) runs
immediately before every bind, for `serve`, the control plane and the gateway
alike. The failure is a start-up error, not a warning:

> refusing to start the *service* on 0.0.0.0:PORT without a token: set
> `CODAPE_API_KEYS`, or bind loopback (the default) and reach it through a local
> proxy

Loopback without a token is the supported local-development case, and the service
says so once at startup (`exposure_note`: `no token configured; loopback only`).

## Configuration

| Variable | Meaning | Default |
|---|---|---|
| `CODAPE_API_KEYS` | Comma-separated service tokens. Every token is trimmed, empty entries dropped. | unset = no tokens |
| `CODAPE_LISTEN_HOST` | Interface to bind. A bare IP avoids a DNS round trip (usable in a container with no resolver); a hostname is resolved. | unset = `127.0.0.1` |
| `CODAPE_IDLE_TIMEOUT` | Seconds before an idle session is swept. | `3600` |

Trim-and-drop-empty is not cosmetic: `CODAPE_API_KEYS="k1,"` used to leave an
empty entry in the list, and an empty entry authenticated any client that sent
*no* token — while the exposure check, seeing a non-empty list, allowed a public
bind. `"a, b"` (space after the comma) used to refuse the correctly-spelled `b`.
Both are handled in `ServiceAuth::new`, and `run_server` in
[`crates/cli/src/orchestrator/session_setup.rs`](../crates/cli/src/orchestrator/session_setup.rs)
builds
the daemon's list through the same parser so the daemon cannot see a different
list than the exposure check did.

## What "authenticated" means per service

| Service | Credential on the wire | Notes |
|---|---|---|
| `codape serve` — WebSocket sessions | the `token` field of the first auth frame (a WebSocket has no header) | `ServerConfig.valid_keys`, via `ServiceAuth::check_token` |
| `codape serve` — `/health` | **none** | deliberately unauthenticated, so it binds `127.0.0.1` only |
| Control plane (environment registration, assignment polling) | `Authorization: Bearer <token>` | auth is checked before any body read or route; `Missing` → 401, `Invalid` → 403 |
| Bridge gateway (the per-environment frame mailbox) | `Authorization: Bearer <token>` | same shape |
| Teleport rendezvous (`/teleport/shares`) | `Authorization: Bearer <token>` **plus** a per-share token | the share token is a capability: whoever has it can read that session ([teleport.md](teleport.md)) |
| Bridge SSH spawn | no bearer at all — an **identity file** | host keys are trust-on-first-use; a *changed* key for a known host fails the spawn ([bridge.md](bridge.md)) |
| `codape mcp serve` | no token | stdio only; its exposure control is the permission model — tools the checker would ask about are not advertised ([mcp.md](mcp.md)) |
| MCP servers codape *connects to* | static `Authorization` header, or OAuth (PKCE / device flow) | tokens in the OS keychain, file fallback `~/.codape/mcp_tokens.json` at `0600` |
| `codape ide bridge` | reads the daemon's state file and presents the recorded local token | falls back to the first `CODAPE_API_KEYS` entry; refuses if neither exists |

Four consequences a client author needs before writing code:

- **`check_token` / `check_authorization` admit anything when no token is
  configured.** That is the loopback convenience, not a remote fallback — the
  startup rule above is what makes it safe. The bridge control plane is documented
  the same way: it "may also be left unauthenticated when no token is configured",
  which is why it is a single-tenant local tool by default.
- **The session daemon is stricter than the shared helper.** With no keys,
  `codape serve` refuses *every* client unless `allow_anonymous` is set — and
  **nothing on the command line sets it**: the `serve` path hard-codes `false`, so
  it exists only for a programmatic caller that has decided it is on a development
  port. So "no keys" means *refuse* for sessions and *admit* for the HTTP-ish
  services; both stay safe only because neither binds publicly without keys.
- **The token list is one variable for everything.** `serve`, the control plane,
  the gateway and the teleport service all read `CODAPE_API_KEYS` through
  `ServiceAuth::from_env`, so a deployment configures it once and cannot make one
  service looser than another by accident.
- **Bearer framing is required and case-insensitive.** Anything that is not
  `Bearer <token>` (wrong scheme, no space, empty value) is reported as `Missing`,
  not `Invalid` — a client seeing "authentication required" has a header problem,
  not a wrong secret.

Matching is constant-time over the whole list (`constant_time_eq`, folded rather
than early-returning) so the work done does not depend on which entry matched, and
a failure response never echoes the expected value
(`AuthError::message` says `invalid token`, nothing more).

## Timeouts and limits a client must respect

From the defaults `codape serve` runs with:

| Limit | Value | Effect on a client |
|---|---|---|
| First frame after TCP connect | **10 s** | send the auth frame immediately; a client that negotiates TLS or reads config first can be closed as `auth timeout` |
| Non-text first message | — | `{"error":"auth required"}` then close |
| Idle read on the socket | **600 s**, and *only* when nothing is in flight | a running query or an unanswered prompt does not count as idle, so a long `cargo build` tool call will not be cut off |
| Session sweep | every 60 s, against `CODAPE_IDLE_TIMEOUT` (default 3600 s) | an abandoned session is swept; a reconnect before that gets it back |
| Messages per connection | 60/min (`rate_limit_per_minute`; the type default is 100) | over the limit answers `{"event":"rate_limited"}`, not an error frame |
| Concurrent sessions | 100 (`max_sessions`) | the 101st auth fails `max sessions reached` |

`/health` is the one endpoint with no auth, which is why it is loopback-bound even
when the WebSocket is exposed elsewhere: it leaks only "how many sessions are
open", and only to the same machine.

## The local daemon token

A loopback `codape serve` started with **no** `CODAPE_API_KEYS` used to be
unusable by an editor unless the user invented a key. It now mints one:

```rust
let token = format!("local_{}", uuid::Uuid::new_v4().simple());
```

and records it in `<config home>/daemon.pid` together with `{pid, address, version}`
(the config home: `CLAUDE_CONFIG_DIR` when set, else `~/.codape` — the file follows the
config home, not the home directory),
through a write that creates the file mode **0600** (`write_private` in
[`cli/src/daemon.rs`](../crates/cli/src/daemon.rs); the mode is set at creation,
because a file left by an older build keeps its old mode through `open`, so an
existing file is tightened rather than trusted).

The reasoning to keep in mind if you copy this design: a client that can read that
file is a client that could already read the session's transcripts in the same
directory. The token keeps *remote* clients out; it was never meant to separate
two users on one machine. A daemon given an explicit `CODAPE_API_KEYS` list
records **no** token — that list is the operator's secret, not the daemon's to
copy onto disk.

`codape serve-status` prints what the file says, including whether the daemon
predates the `version` field (then: unadvertised wire contract, not "version 1").

## Roles are not credentials

A session opens as `remote` (default) or `bridge`, named in the auth frame's
`role` field:

```json
{"token": "...", "role": "bridge"}
```

A role **narrows** what the session may do — the command whitelist per role, the
safety level applied to `command` requests — and never widens it, so a client
claiming `remote` gets no less than it was entitled to and claiming `bridge` buys
it nothing its token does not already allow. It is a statement by the client, not
an assertion by the server, which is why the whitelist check lives in
`Connection::resolve_command` rather than in the auth path.

Sessions also outlive their connection (#182): `session_id` belongs to the daemon,
so a reconnect may reattach to it. A session id is **not** a credential —
reattaching requires the same token that opened the session, and a mismatch is
reported exactly like an unknown id (`session unknown`, which starts a fresh
session) so the check cannot be used to enumerate live ids.

## Where secrets are kept, and where they are not

The repo has a small number of hard conventions that any deployment doc has to fit
rather than contradict:

- **0600**, set at creation. `<config home>/daemon.pid`,
  `~/.codape/bridge_tokens.json`, `~/.codape/mcp_tokens.json`, and
  `codape mcp export-token` output. The mode is applied when the file is created
  (and an existing file is tightened), because `open` keeps an old file's mode and
  a reader can win the race between create and `set_permissions`.
- **Provider keys may live in the OS keychain.** `api_key` accepts a
  `keyring://<item>` reference resolved against keychain service `codape`; the
  file fallback is created through a sibling temp file at `0600` plus a rename, and
  on Windows the DACL is verified with **fail-closed** behaviour
  ([config.md](config.md)). `CODAPE_DISABLE_KEYCHAIN` forces the file path.
- **Project and local settings cannot carry credentials.** `api_key` is classified
  as a credential-or-endpoint control, so it is stripped from repo-level settings
  and provider endpoint overrides are honoured only from the user/managed layers —
  a cloned repository cannot silently redirect your traffic or exfiltrate a key.
  Display masks `api_key`, `*_key`, `*token`, `env` and telemetry headers.
- **The session database stores no tokens at all.** `server-sessions.db` keeps a
  salted, truncated SHA-256 fingerprint per session; a legacy database that held
  plaintext tokens is dropped with a loud warning rather than migrated. So a
  leaked daemon DB is not a leaked key list — and a restored daemon cannot hand a
  client its original token, which is one reason reattach checks the presented
  token rather than deriving it.

## TLS

`codape serve` terminates no TLS: it accepts plain `ws://`. A `wss://` URL means
something in front of it (a reverse proxy, a tunnel) is doing that work. TLS *is*
implemented on the client side — the bridge dials `wss://` through
`connect_async_tls_with_config` with webpki roots
(`connect_async_tls_with_config` in
[`crates/bridge/src/ws_transport.rs`](../crates/bridge/src/ws_transport.rs)) — so an
exposed deployment is: proxy terminates TLS → forwards to loopback `codape serve`.
Since the daemon sees a plain local connection, the token is what distinguishes
clients, and the proxy must not be reachable without it.

## Two things worth knowing

- **Teleport: the service always required a bearer token; the client only sends
  one now.** [`server/src/teleport.rs`](../crates/server/src/teleport.rs)
  authenticates before dispatch, while
  [`bridge/src/teleport.rs`](../crates/bridge/src/teleport.rs) originally used a
  bare HTTP client configured only by `CODAPE_TELEPORT_URL` — so a
  token-configured rendezvous was unreachable from `/teleport --share`, and the
  failure said nothing more than `401 Unauthorized`. The client now presents
  `CODAPE_TELEPORT_TOKEN`, falling back to the first `CODAPE_API_KEYS` entry (the
  list the service itself reads), and the service's own instruction is carried into
  the error. Still true, and deliberate: the **share token is a capability**, not an
  identity — anyone holding it can read that session, which is why `list` sits
  behind the service token and a finished share should be revoked.
- **The bridge gateway relays frames and says out loud that it does not
  authenticate the operator**
  ([`server/src/gateway.rs`](../crates/server/src/gateway.rs)): the mailbox "does
  not decide who may read it". The bearer check there is a *service* gate, not an
  identity system — one token means one trust domain. Multi-tenant use needs
  ownership decided by the control plane's registration records, which is not the
  same thing and is not implemented there today.

Relay does have one real authorisation rule: a permission confirmation authorises
**exactly one** forwarded call and a replay is refused, and `authorization`,
`cookie` and `x-api-key` headers are stripped from forwarded requests so a token
used to reach the relay is not handed to the tool behind it.

## Provider-credential traps that look like auth bugs

These are [config.md](config.md) territory, but they surface as authentication
failures often enough to list:

- **`ANTHROPIC_AUTH_TOKEN` outranks `ANTHROPIC_API_KEY`.** A harness that sets the
  key but inherits a token from its own environment talks to a different account
  than it thinks. The SDK tests therefore pass a complete environment
  (`inheritEnv: false`) rather than merging.
- **Non-first-party hosts resolve to the `custom` provider profile**, which changed
  how the default thinking budget applied and cost three Terminal-Bench trials
  before #179 diagnosed it. If a gateway behaves differently from
  `api.anthropic.com`, check the profile before the gateway
  ([campaign notes](benchmarks/tb-campaign-2026-12.md)).
- **A `~/.codape/settings.json` wins over the environment** for `api_key`. A CI
  runner with a developer's home directory is running as that developer.

## Checklist for a new surface

1. Get the token from wherever your host keeps secrets — never from a command line
   (`ps` shows it) and never in a URL (proxies log it). The daemon's state file is
   the loopback convention; a real deployment uses its own secret store.
2. Send it as `Authorization: Bearer` for HTTP-ish services, or as the `token`
   field of the WebSocket auth frame for the session daemon.
3. Treat a failed auth as terminal for that connection: the session daemon answers
   `{"error": "..."}` and closes, and no retry is implied.
4. Do not cache `session_id` across a token change; reattach requires the token
   that opened the session.
5. Bind loopback and proxy. Do not set `CODAPE_LISTEN_HOST` to a public address and
   rely on "nobody will find the port".
