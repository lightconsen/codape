# Surfaces

A **surface** is the product a session is presented in: the terminal, an IDE
panel, a desktop window, a web page, a chat product. It is not a widget toolkit
and not a rendering API. The abstraction in `codape-core::surface` answers one
question — *which front end is showing this session, and what can it present?* —
and gives the engine, the mod runtime and every host the same answer.

Codape ships **one** surface implementation, the terminal — the only
`UiSurface` this repository renders. The abstraction exists so that adding a
second one is a host-side project, not a fork of the engine or the mod runtime,
and that is not just a claim about intent: the element tree, the panel updates,
the button press and the surface's *identity* all cross the machine-readable
protocols, so a host outside this process can be a surface with nothing to
install beyond a socket or a subprocess. This file is the presentation half;
[building-surfaces.md](building-surfaces.md) is the transport half — which
protocol to drive, what a host must handle, and how to test it.

## The types

| Type | Meaning |
| --- | --- |
| `SurfaceId` | Validated stable name (`[a-z0-9_-]`, at most 32 characters). `SurfaceId::TERMINAL` is `"terminal"`. This is what a mod sees as `e.surface`. |
| `SurfaceCapabilities` | `{ interactive, mouse, images }`. The terminal constant is `{ true, true, false }` (the floor for a surface nobody probed); a terminal with truecolor reports `images: true`. `TEXT_ONLY` is `{ false, false, false }`. Mods see it as `e.surfaceCapabilities`. |
| `SurfaceDescriptor` | `SurfaceId` + `SurfaceCapabilities`. The host passes it to the runtime; `SurfaceDescriptor::terminal()` is the default. |
| `UiSurface` | The trait a host implements: `descriptor()` and `render_text(elements, width)`. |
| `SurfaceRegistry` | The surfaces a host can present, plus the active one. Registering does not change the active surface; `set_active` does. The first registration becomes active. |

`render_text` is the lowest-common-denominator presentation used by headless
transcripts, wire clients and tests. A rich surface keeps it as a fallback and
renders `UiElement`s natively for its own medium.

## How a mod contribution reaches a surface

```
mod hook returns $.ui.render(...)
        │
        ▼
HookFireResult.ui ──► EngineEvent::ModUi(Vec<UiElement>)
        │
        ├─ in-process host: the active surface renders the tree
        │     terminal: ratatui block + hit regions (TUI), or render_text (headless)
        │
        └─ out-of-process host:
              stream-json          → {"type":"system","subtype":"mod_ui","elements":[...]}
                       {"type":"mod_action","id":"…"}  ← the host's press, on stdin
              daemon WebSocket     → {"type":"mod_ui","elements":[...]}
                       {"type":"mod_activate","pressed":"…"}  ← the same press, framed
```

Activation is surface-agnostic: a surface delivers the button `id` to
`ModUiHandle::activate(id)`, which runs the mod's `$.ui.onActivate` handler and
returns the elements to render in its place. The terminal routes both `Enter`
and mouse clicks through it.

A mod has a second, unrelated contribution path. `$.ui.panel(slot, …)` does
not render a block: it names a slot the host keeps, so the surface holds the
tree until the mod replaces or clears it.

```
mod hook returns $.ui.panel(slot, ...) / $.ui.clearPanel(slot)
        │
        ▼
HookFireResult.panel_updates ──► EngineEvent::ModPanel(Vec<ModPanelUpdate>)
        │
        ├─ in-process host: the active surface applies them to its own slots
        │     terminal: codape_ui::panel::PanelStore, drawn in its own band
        │
        └─ out-of-process host:
              stream-json          → {"type":"system","subtype":"mod_panel","updates":[...]}
              daemon WebSocket     → {"type":"mod_panel","updates":[...]}
```

The operations (`set` / `clear`, each naming its slot) are what cross the
boundary, so a host can hold the same slots across turns and no mod can erase
another's panel by rendering its own. The store is plain data by design: it
owns which slots exist and in what order, and the drawing belongs to whichever
surface shows it.

The descriptor also travels to mods: `$.session.surface` is the active id and
`$.session.surfaceCapabilities` is the capability object. A mod that renders a
button can check `interactive` first, and a mod that changes behaviour per
surface branches on the id — with no assumption that the surface is the
terminal.

## What is implemented

- `codape-core::surface` — the ids, capabilities, descriptor, trait and
  registry, with tests for validation, duplicate registration and selection.
- `codape-ui::surface::TerminalSurface` — the terminal implementation. It
  reports `interactive: true, mouse: true`, takes `images` from the live
  terminal (`TerminalSurface::new` asks the same `ImageProtocol` detection the
  transcript uses, so the capability and the renderer cannot disagree), and
  renders through the same text renderer the headless transcript uses.
  `TerminalSurface::with_images(bool)` is the pure seam for a caller that
  already knows.
- The CLI registers exactly that surface when it builds the mod session, and
  passes `active_descriptor()` into `ModSession`.
- Two transports carry the tree **and** the activation, and both are described by a
  committed schema: stream-json's `system`/`mod_ui` frame with a `mod_action` line on
  stdin, and the daemon's `mod_ui` frame with `mod_activate`. A host can render a mod's
  UI and click its buttons without this repository's code in its process.
- A third vocabulary exists in the code and is **not one of them**, and its halves
  are not equally alive. `codape_core::wire_protocol`'s `WireEvent` is the
  **agent-log format**: `run_agent_task` serializes every event through
  `engine_event_to_wire` into `~/.codape/agent_logs/<id>.jsonl`, and
  `read_agent_log` parses it back — a real producer and consumer, but a *file*,
  not a live channel; `WireToolResult` separately rides the daemon's own
  `tool_call_end` frame. The client→server half — `WireRequest`, its codec, and
  the `WireTransport` trait with its stdio/in-memory backends — has no
  constructor outside tests and test support, and **is marked dormant by
  decision**: reserved as the starting point for a future out-of-process request
  channel, not deprecated, and not a path any host may be pointed at while no
  binary writes the other end. The code carries the same verdict in its docs
  (`wire_protocol.rs`, `wire_transport.rs`).
- Mod panels carry the same two ways: the stream `mod_panel` frame and the daemon's
  `mod_panel`. The terminal draws them from
  `codape_ui::panel::PanelStore` in a band between the transcript and the prompt.
  A headless run draws none — it has no slot to hold — but it still *emits* them,
  because those frames are the host's contract rather than this process's
  rendering plan.

Only the terminal is registered as a `UiSurface` *in this process*: nothing here
draws `UiElement`s inside an editor. An editor that attaches to the daemon as a
surface does get the tree, the panels and the press — what it has to write itself
is the renderer, which is the point of the split. `codape ide bridge` reaches a
running session over the daemon (see
[mcp.md](mcp.md#reaching-a-running-session-from-an-editor)), and served sessions
load mods on the same `CODAPE_MODS` opt-in the CLI uses, so the path an
element-rendering host needs exists end to end. What remains unbuilt is the host:
an editor-side renderer for `UiElement`.

## What the handshake tells a surface

Two facts a host needs are answered before it can render anything, and both are in the
committed schemas rather than only in prose:

- **The daemon's pre-session replies are frames.** The auth ack
  (`{session_id, protocol_version}`) and the auth refusal (`{error, code}`) used to be
  assembled with `format!`, which left them out of `schemas/daemon-ws-v1.json` — so a
  host doing the thing the schema exists for, validating every frame, failed on the
  first frame of every connection: the one that announces the protocol version. They
  are `WsAck` / `WsAuthRejected` now, arms of the same union as everything else.
- **A refusal names itself.** `code` is one of `session_busy`, `unauthorized`,
  `empty_api_key`, `max_sessions`, `unconfigured`. `session_busy` is the one a host has
  to be able to tell apart: it means the session is real and someone else holds it, so
  reconnecting is the right move, whereas `unauthorized` never becomes right on retry.
  Before the field, both arrived as undifferentiated prose and an SDK could only label
  the whole set `auth`.
- **The permission mode travels with the session.** `session_ready` carries
  `permission_mode` on the daemon; the stream-json handshake carries it beside the
  capability map. It is not a capability — `can_use_tool: true` says the approval
  channel is wired, and in `plan` or `dont-ask` a gated tool is denied **without
  asking** over that same wired channel. A surface that builds an approval UI needs the
  mode to know that waiting is not the same as broken. `codape serve --permissions
  <MODE>` pins it; a mode nobody can parse stops the daemon rather than quietly becoming
  `default`.

The element tree itself is described too: `UiElement` (`text` / `box` / `button`, with
`box.children` recursing to `$ref: #/$defs/UiElement`) and `ModPanelUpdate`
(`set` / `clear`) are generated from the Rust types `codape-core` now declares, so a
host's renderer types come from the contract rather than from guessing at JSON. The
stream transport's copy of the tree still arrives inside an open `system` frame, which
[`building-surfaces.md`](building-surfaces.md) spells out.

## Identity over the protocol

A mod asks the surface one question — *where am I* — through `e.surface` and
`e.surfaceCapabilities`. For a session served by `codape serve`, the id comes from
the client and the capabilities come from the transport, and that split is the
whole design:

| | Who decides | Why |
|---|---|---|
| `e.surface` (the id) | **the host** — on the daemon's auth frame (`surface`), or for a subprocess host via `--surface` / `CODAPE_SURFACE` | Only the client knows whether it is an editor panel, a desktop window or a browser. Before the field existed, every served session answered `web`, which made a mod's `ide` check permanently false rather than merely default. |
| `e.surfaceCapabilities` | **the runtime**, from the shape of the run | These are facts about the channel, not about the software at its end. A served session reports `{ interactive: true, mouse: false, images: false }` because a press crosses the socket and a pointer event never does. A headless subprocess reports `interactive: true` only while a press channel exists (stream-json carries `mod_action`); a text-only `-p` run says `interactive: false, mouse: false, images: false`, because nothing it draws can be clicked. Letting a host claim `mouse: true` would only persuade mods to draw affordances that can never be reached. |

Four rules fall out of it:

- **An invalid or absent declaration becomes `web`, not an error.** The field is a
  presentation hint; refusing a connection over a typo would turn a cosmetic
  mistake into an outage. `resolve_surface`
  ([`server/src/session/protocol.rs`](../crates/server/src/session/protocol.rs))
  validates the id and logs when it discards one.
- **The id is a name, not an enum.** `SurfaceId` accepts any `[a-z0-9_-]` string,
  so `my-app` is a legitimate answer and a mod may branch on it; the
  `KNOWN_SURFACE_IDS` four are the names this project has spoken for.
- **The surface belongs to whoever builds the engine.** A mod runtime reads the
  descriptor when it loads, and the engine is built on the session's first query —
  so a reattaching client that declares a different id does not retroactively
  change what the mods already saw. Attaching late means inheriting the first
  connection's answer.
- **`terminal` is never a served session's answer.** Nothing over a socket is the
  terminal, and a mod that only makes sense there is meant to check for it.
  A *subprocess* host that declares nothing keeps the name too — the process is a
  terminal, even when whatever reads its stdout is not.
- **The flag is ignored in the interactive loop, with a note.** There the surface is
  not a claim: the TUI is the terminal, it has a pointer, and it draws. It exists
  for the case where the reader of the frames is something else.

```jsonc
// the auth frame of a surface declaring itself
{"token": "…", "role": "remote", "surface": "ide", "version": 1}
```

```sh
# the same claim on the subprocess transport
codape -p --output-format stream-json --surface ide "…"
CODAPE_SURFACE=desktop codape -p --output-format stream-json "…"
```

An id outside `[a-z0-9_-]` is refused by the flag parser — a typo there would
silently change what every mod renders — whereas the daemon's field falls back to
`web`, because a connection should not die over a hint.

## Adding a surface

1. Implement `UiSurface` for the host's type — `descriptor()` and
   `render_text()`; render `UiElement`s with the host's own widgets.
2. Register it in a `SurfaceRegistry` and `set_active` when that host is the
   one presenting the session.
3. Pass `active_descriptor()` as `ModSession.surface`. A host that is out of
   process declares the same fact on the daemon's auth frame
   (`{"token": …, "surface": "ide"}`) — the only part of a surface's identity a
   client may declare; see *Identity over the protocol* above.
4. Route button activation to `ModUiHandle::activate`.
5. For an out-of-process host, consume `WireEvent::ModUi` (or the stream-json
   `system`/`mod_ui` frame) and send activation back over the same channel the
   host already answers on: the stream-json run reads `{"type":"mod_action",
   "id":"…"}` lines from stdin and replies with fresh `mod_ui`/`mod_panel`
   frames, advertised by the handshake's `mod_ui` capability and implemented in
   `ReplLoop::emit_mod_activation`. The daemon's WebSocket carries the same pair —
   `mod_ui` / `mod_panel` out during the query, `mod_activate` in — and
   `serve_engine_factory` loads mods on the CLI's own opt-in. The surface a served
   mod sees is the one the client declared on its auth frame (`surface`), falling back
   to `web` only when the declaration is absent or not a valid id — **not** `web`
   because it is served, which is what this line claimed before the `surface` field
   existed.
6. If the host has somewhere to keep a panel, consume `WireEvent::ModPanel`
   (the `system`/`mod_panel` frame) and apply each `set`/`clear` to a slot of
   its own. Skipping this step is fine — panels are the one contribution a host
   may decline without losing anything else.

No change is needed in the engine, `crates/mods`, or the element schema. The
element tree is the shared contract; the surface decides how it looks.

## Where the session lives

A second surface does not depend on `crates/cli`. The parts of a session that
are not presentation are in **`codape-session`**:

| In `codape-session` | Stays in `crates/cli` |
| --- | --- |
| `SessionHost` — the engine handles, plugins, skills, memory, permissions, hooks, MCP, the resolved options, the transcript, the sandbox roots | `ReplLoop` — the nine fields a terminal owns: prompt history, command history, the mod-UI handle, the cron receiver, the two hot-reload watchers, UI preferences, shell results, voice runs |
| `runtime_tools`, `session_lifecycle`, `session_resume`, `session_lists`, `provider`, `plugin_monitors`, `plugins` | the CLI argument types, `orchestrator/` (the startup sequencer), the terminal slices |
| `impl SessionHost`: telemetry, MCP operations, hook lifecycle, session state, background work, event draining | `impl ReplLoop`: input, events, theme, turn entry, `submit_prompt` |

The dependency runs one way: `cli` → `codape-session`. `ReplLoop` holds a
`SessionHost` and reaches its state through it.

`submit_prompt` and the construction functions stay with the CLI on purpose —
one produces a terminal reason *and* dispatches the result to a surface, and the
other builds the type that holds the terminal fields. A host that is not the
terminal implements its own turn submission against `SessionHost`.

The one shared data type that used to sit above this line is `Picker` (the
title-plus-rows list). It is in `codape-core`, because it is data with no
dependencies, and both the session and the UI need to build one.

## Boundaries

- `images` means "this surface can put a picture in front of a person", and the
  terminal answers it from what it can actually draw: truecolor gets `true`
  (the transcript draws attachments as half-block cells — `--image`,
  `@shot.png`, Ctrl+V), a terminal without it gets `false`. The *element tree*
  still has no image element, so a mod cannot put a picture into a `UiElement`
  on any surface; the flag describes the surface, not the mod API. See
  [ui.md](ui.md#pictures-in-the-transcript).
- A surface that reports `interactive: false` still receives hooks and UI; it is
  the host's job to hide affordances it cannot honour. A *served* session cannot
  make that report at all: it is given `interactive: true`, because a press
  crosses its socket — by construction, not by claim.
- The registry is in-memory and per session. Persisting a preference for a
  surface is a host concern, not part of this contract.
