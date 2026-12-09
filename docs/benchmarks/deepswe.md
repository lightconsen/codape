# DeepSWE — plan

Status: **planned, not yet run.** This file is the plan; once a run exists it
gets a run-history section like [terminal-bench.md](terminal-bench.md) and a
row in the [failure ledger](benchmark.md#failure-ledger).

## What it is

[DeepSWE](https://deepswe.datacurve.ai/) (Datacurve) is a long-horizon
software-engineering benchmark: **113 original tasks drawn from active
open-source repositories**, built to resist contamination ([paper](https://arxiv.org/html/2607.07946v1)).
Every model is run on the **same `mini-swe-agent` harness**, and the board
reports **Pass@1 with cost and time**. A [v1.1](https://deepswe.datacurve.ai/blog/deepswe-v1-1)
refresh exists. Aggregator scores disagree widely because they mix harnesses,
effort settings and fallback configs — the official Datacurve board is the
reference, not a mirror.

## Why codape should run it

Terminal-Bench tasks are short enough that a run rarely crosses a compaction
boundary. DeepSWE's tasks are **long-horizon**, which is exactly where codape's
December hardening lives or dies:

- the **thinking budget** (#133/#134) — does a 10 240-token budget still leave
  room for a tool call after twenty turns of accumulated context?
- **stall continuation** (#127) — does a thinking-only wall on turn 40 get
  nudged back to work, or does the run die `error_no_output` the way
  `html-js-filter` did?
- **compaction** (#127) — does the escalation ladder actually shrink a
  reasoning-heavy context on a task that runs for an hour, not ten minutes?

TB proved these fixes on short tasks; DeepSWE is the probe that asks whether
they hold on the long ones. It is also **anti-contamination by construction**,
which avoids the fixture-defect class that cost the TB 0.1.1 campaign 31
patches.

## What we have to build

DeepSWE runs agents on `mini-swe-agent`, not on Harbor. The work is an adapter
that puts **codape as the agent** on their harness — the same shape as
[`codape_harbor_agent.py`](../../scripts/external-benchmarks/terminal-bench/codape_harbor_agent.py):

1. Read the task's repo + instruction from DeepSWE's format.
2. Drive `codape -p --output-format stream-json` (protocol v1, see
   [agent-protocol.md](../agent-protocol.md)) against the task workspace.
3. Convert codape's frames to whatever trajectory format DeepSWE grades, and
   map the terminal `result` subtype to their Pass@1 / timeout / error vocabulary.
4. Record cost from the `result` frame's usage (the price-table path the TB
   adapter already uses).

The adapter gets the same treatment as the Harbor one: a CI check group with
fault injection, so a conversion bug is a red check rather than a wrong score
on a paid run.

## Run protocol

- **Binary**: a pinned release (0.2.7+), never a working-tree build — the
  provenance lesson from the v0.2.2 control arm.
- **Pair attribution**: run codape, and on any failure run Claude Code on the
  **same task and same model**. codape fails / Claude passes → agent defect;
  both fail → model-level. This is the method already used in
  [tb-codape-vs-claude.md](tb-codape-vs-claude.md).
- **Repeats**: long tasks are high-variance; three attempts per task before
  calling a failure real (the TB reliability lesson: a single attempt is not a
  pass).
- **Budget**: cap wall-clock per task and record `model_ms`/`tool_ms` split, so
  a thinking-wall death is distinguishable from a genuine timeout.

## What a result would mean

- codape passes a long task Claude also passes → the hardening holds at depth.
- codape dies `error_no_output` / `error_during_execution` where Claude
  finishes → a **new harness defect**, filed in the ledger with a trajectory
  triage and a fix PR.
- both fail the same assertion → model-level, recorded, not chased.

## Open questions

- Does DeepSWE's grader accept an arbitrary agent trajectory, or does it
  require `mini-swe-agent`'s exact format? (Determines adapter scope.)
- Is the task set downloadable for self-hosted runs, or submission-only?
- Which model/gateway to pair on — `deepseek-v4.1-flash` (matches the TB
  control) or the GLM endpoint the December campaign used.

## Sources

- [DeepSWE official board](https://deepswe.datacurve.ai/)
- [DeepSWE v1.1](https://deepswe.datacurve.ai/blog/deepswe-v1-1)
- [Paper (arXiv 2607.07946)](https://arxiv.org/html/2607.07946v1)
