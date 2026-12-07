# The session host, and the terminal that presents it

A **host** is what runs a session: it assembles the engine, drives a turn, and
serves the events, permission prompts and UI elements that come back. A
**surface** is what presents that session to a person — the terminal today,
something else later ([surfaces.md](surfaces.md) has the presentation half).

`crates/cli` holds both, fused: `ReplLoop` owns the engine *and* the terminal's
prompt history. This file records where the line between them actually falls,
field by field, so that extracting a host crate is a move rather than a
redesign.

## The rule

Ownership is decided by **what must exist for the session to run at all**, not
by who reads the value:

- **Host** — the session cannot run without it, whatever is presenting it. The
  terminal may *read* it to draw (it reads `session`, `mcp`, `permissions`),
  and that is not a claim on ownership.
- **Terminal** — it exists only because a terminal is the thing presenting the
  session: prompt history, tool-activity rows, UI preferences, the `!`-command
  result rows.

The distinction matters because "who touches it" does not answer the question.
21 of the 40 fields are touched from both sides; most of those are host state
the TUI reads to render, which is exactly what a second surface would also do.

## The fields

`ReplLoop` is defined at `crates/cli/src/repl.rs:83`. Usage counts are
dot-accesses (`.field`) across `crates/cli/src`, excluding tests; **ui** is the
terminal-presentation files (`tui.rs`, `run_tui.rs`, `pickers.rs`,
`ui_actions.rs`, `session_state.rs`, `settings_menu.rs`, `session_lists.rs`,
`welcome.rs`, `external_editor.rs`, `voice_input.rs`, `output_styles.rs`).

### Host — 31 fields

| field | why it is the host's | ui / host |
|---|---|---|
| `commands` | the slash-command registry the session dispatches through | 1 / 20 |
| `model` | which model to call, how much it may emit | 1 / 72 |
| `telemetry` | `tool_used`, `api_call`, `error` events | 0 / 12 |
| `plugins` | what the active plugins contributed | 3 / 48 |
| `skills` | discovered skills, advertised to the model each turn | 0 / 12 |
| `extra_sandbox_roots` | `--add-dir`, shared with every sub-agent dispatcher | 0 / 1 |
| `cwd` | the working directory tools execute in | 20 / 77 |
| `running` | whether the loop continues | 2 / 16 |
| `setup_error` | a setup failure that must stop the session — headless consults it | 1 / 4 |
| `last_terminal` | why the last turn ended, "recorded for the headless driver" | 0 / 4 |
| `session` | the engine and everything the CLI talks to it through | 28 / 153 |
| `background` | shell and agent work off the turn's critical path | 0 / 16 |
| `memory` | session and long-term memory, and consolidation | 1 / 16 |
| `pending_setup` | a lifecycle hook queued by a synchronous command path | 0 / 2 |
| `pending_deferred` | work a synchronous command handed to the loop | 0 / 6 |
| `last_backfill` | what the last `/backfill-sessions` did | 0 / 2 |
| `checkpoint_store` | edit tools snapshot through it; `/rewind` restores | 0 / 1 |
| `hooks` | what was configured, and how many the executor runs | 0 / 10 |
| `hook_details` | one line per installed hook, in run order | 0 / 2 |
| `protocol_sink` | where `--output-format stream-json` goes | 0 / 4 |
| `permissions` | how tool calls are approved for this session | 5 / 38 |
| `agents` | the tool dispatcher and the sub-agent handles | 11 / 33 |
| `mcp` | MCP servers, their prompts, anything waiting on an answer | 15 / 73 |
| `artifacts` | the artifact server, kept alive for the session | 0 / 5 |
| `running_query` | the running turn, so a key handler can stop it | 2 / 2 |
| `teleport_manager` | session sharing and directory switching | 0 / 1 |
| `options` | session-shaping flags resolved into feature flags | 3 / 82 |
| `transcript` | the transcript writer, started on the first persist | 3 / 12 |
| `workflow_enabled` | the already-registered Workflow tool's enable bit | 0 / 1 |
| `tools` | in-flight tool calls (the terminal draws the rows from it) | 0 / 12 |
| `macro_registry` | user-defined command sequences, expanded at dispatch | 2 / 8 |

### Terminal — 8 fields

| field | why it is the terminal's | ui / host |
|---|---|---|
| `history` | prompt history, readline-style | 8 / 16 |
| `command_history` | command history **with persistence** | 2 / 6 |
| `ui` | keybindings, theme, the elapsed-time clock | 17 / 32 |
| `shell_results` | output of `!` commands, appended as a row | 1 / 2 |
| `voice_runs` | voice transcription runs, off the loop's critical path | 1 / 1 |
| `config_changed_rx` | "change batches for the TUI's `select!`" — headless builds its own watcher because it has no event loop to select on | 1 / 0 |
| `config_watcher` | the watcher that feeds the receiver above | 1 / 0 |
| `cron_rx` | drained by the interactive event loop | 2 / 0 |

`config_watcher` and `config_changed_rx` are a pair: the watcher must outlive
the session's interest in it (`notify` stops when the watcher drops), and the
receiver is only useful to something that can `select!` on it. A host that is
not a terminal loop uses `spawn_headless_file_watcher` instead.

## What the table cannot decide

39 of the 40 fields take a single owner, so the seam is in the right place:
the split is between *running a session* and *presenting it in a terminal*, and
both halves are real. One field does not, and three more are assigned but
**written from both sides**, so they would need their cross-side writes
re-pointed before a second surface could be honest about them. These four are
the reason this file exists:

| field | what straddles it |
|---|---|
| `mods` | `ModState` is two things. **Terminal:** `ui_handle` (its only caller takes `UiState` and `ModUiFocus`) and `disabled_reported` (written only by `run_tui`). **Host:** `submit_queue` and the `auto_turns` / `prompts_this_turn` guard — `headless.rs` drains the queue and runs the same `plan_mod_drain`, so neither is the terminal's. |
| `history` | prompt history is terminal, but `commands.rs` and `background.rs` read it, so a second surface would need its own unless the reads are re-pointed |
| `command_history` | the same value is both the session's persisted command log and the arrow-key recall buffer |
| `ui` | terminal-owned preferences that host code reads to render the statusline |

This row was wrong in the first draft, which put `submit_queue` on the terminal side because `repl/config.rs` writes it. Reading the readers instead of the writers is what settled it: `headless.rs` drains that queue and runs the same drain guard, and headless is not a terminal. The evidence beat the guess, which is the argument for gathering the field's readers before assigning it.

`mods` is the clearest case and the one to do first: `ModState` is not one
thing. Splitting it into the loop guard (host) and the UI handle (terminal) is
a change to `crates/cli`, not to the engine, and it is the smallest edit that
makes the rest of the table true.

## Verdict

The seam is correctly placed. The refactor plan made this the gate on the
whole host-extraction workstream: if the fields had not separated into two
groups, the host crate would have been the wrong extraction and the work was
to stop here rather than push on.

It did separate: 31 fields are the host's, 8 are the terminal's, and the one
unassigned field plus the three cross-written ones are each a small, nameable
split rather than a sign the line is in the wrong place. **B0.2 — putting the
two assembly paths on one constructor — can proceed**, and the `mods` split
should land with it.
