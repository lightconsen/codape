# Teleport: moving a session between machines

`/teleport` moves a conversation. It has two halves:

- **Directory switching** — `/teleport <directory>` saves the session into
  `<directory>/.codape/teleport_state.json`, changes the working directory, and
  loads whatever session that directory holds. This works offline, with no
  service involved.
- **Sharing** — `/teleport --share` produces a token, and `/teleport --join
  <token>` restores the session behind it. On its own the token refers to a file
  under `~/.codape/teleport/shared`, which only works on the same machine.
  Point both machines at a rendezvous service and the token works across them.

## The rendezvous service

```bash
# On a host both machines can reach:
codape teleport-service --port 8787            # keeps shares for a week
codape teleport-service --port 8787 --ttl-secs 3600

# On each machine:
export CODAPE_TELEPORT_URL=http://teleport.internal:8787
# The service was started with CODAPE_API_KEYS, so clients need a token:
export CODAPE_TELEPORT_TOKEN=<one of the service's keys>   # or set CODAPE_API_KEYS here
```

Then in one session `/teleport --share` prints a token, and on the other
machine `/teleport --join <token>` restores the conversation (messages, usage,
cost and the original working directory) and switches to it.

`/teleport --list` and `/teleport --revoke <token>` act on the service too. The
service stores the snapshot under an unguessable token until it is revoked or
its time to live runs out (one week by default), and keeps no history.

### HTTP surface

| Request | Effect |
|---|---|
| `POST /teleport/shares` with `{"snapshot": {...}}` | `201 {"token": "..."}` |
| `GET /teleport/shares` | `{"shares": [{"token","session_id","created_at"}]}` |
| `GET /teleport/shares/<token>` | the snapshot, or `404` when unknown or expired |
| `DELETE /teleport/shares/<token>` | `204`, or `404` when it is already gone |

### Security

Two credentials are in play and they do different jobs.

**The service token** is what keeps the rendezvous from being an open mailbox.
`codape teleport-service` reads `CODAPE_API_KEYS` (the same variable every other
service reads) and authenticates **before dispatch**, so no endpoint can be added
later that forgets to: a missing `Authorization: Bearer` is `401`, a wrong one is
`403`, and a bind to anything but loopback with no token configured is refused at
startup rather than served open.

Clients present it in this order:

1. `CODAPE_TELEPORT_TOKEN`, if set;
2. otherwise the first non-empty entry of `CODAPE_API_KEYS`, which is what makes a
   host that already shares the deployment's key list work with no extra setting.

That fallback exists because the service *used to* authenticate every request
while the client never sent a header at all — a token-configured rendezvous was
simply unreachable from `/teleport --share`, and the failure said only
`sharing failed (401 Unauthorized)`. Both halves are covered by tests now
(`crates/bridge/tests/teleport_rendezvous.rs`), including the requirement that the
service's own instruction reaches the caller rather than being flattened into a
status code.

**The share token** is a capability, not an identity: anyone who has it can read
the session it names, which contains the conversation. That is why `list` is
behind the service token (the listing hands out every share token) and why a share
should be revoked once the other side has joined. The service speaks plain HTTP —
run it behind the deployment's TLS, and revoke a share when it is done with.

`/teleport` never sends the provider credential; the snapshot holds messages,
usage, cost, the title, the working directory and a revision hash.

## What a join restores

The snapshot is the portable part of a session: messages, token usage, cost,
title, working directory and the revision hash the delta sync uses. It is not
the whole session state — pending permissions, background tasks and the
provider client stay with the process that owns them, which is why a joined
session starts a fresh turn rather than resuming an in-flight one.

## Tests

- `crates/server/src/teleport.rs` — the store: share/join/list/revoke, time to
  live, a snapshot without a session id is refused, path parsing.
- `crates/bridge/tests/teleport_rendezvous.rs` — the client against the real
  service on a loopback port: share on one manager, join on a second one that
  shares nothing but the URL; list with its session id; revoke ends the share;
  an unreachable service is a service error, not a panic.
