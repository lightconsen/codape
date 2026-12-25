# Benchmark testing summary and next steps

A consolidated view of the benchmark work completed through 2026-12-24 and the
plan for continuing to test, find codape defects, and raise capability. The
detailed evidence and job ids live in
[tb-campaign-2026-12.md](tb-campaign-2026-12.md).

## 1. Where the testing stands

### Terminal-Bench 4.1 (December campaign)

- All **54/54** host-runnable tasks (2 vCPU / 4 GB) were covered; **9 solved**.
  The remaining 12 of the suite need ≥8 CPU / 16 GB / H100 class hardware (B1).
- Every unsolved core failure was paired with the Claude Code arm on the same
  model/channel and came back **model-level** (atrx 12/16, vba 27–28/29,
  pretrain/biped, etc.). Receipt scans over 2,553 agent turns found **0 loop
  pathologies and 0 thinking walls** (0 `max_tokens`).
- Engine/pipeline fixes that came out of TB 4.1: #215 (docs-only CI gating),
  #220 (loop detector collapses auto-background receipts), #223 (bounded
  teardown joins), #224 (exit watchdog), #226 (adapter raw stream + per-step
  metrics), #229 (per-message stats frames), #238 (`budget_usd` kwarg), #240
  (transient in-flight 402 retries).

### Dataset-switch phase (2026-12-19 → 12-24)

- **Six datasets probed**, all with `codape_harbor_agent` unchanged:
  long-horizon-terminal-bench-2.0, terminal-bench-2-1, terminal-bench-pro
  (docker.io subset only), terminal-bench-science, swe-bench-verified,
  cais/swebenchpro. tau3/tau2 were skipped (need a user simulator);
  terminal-bench-pro is blocked on this host because 198/200 base images live
  on an unreachable Aliyun registry.
- **long-horizon-terminal-bench-2.0**:
  - default 90-min budget, 17 tasks: 1 solved (`openssl_pkits_name_constraints__05`
    1.0), 6 normal partials (0.50–0.65), **10 `AgentTimeoutError`**; mean 0.412.
  - extended budget xb1 (`agent_timeout_multiplier=2`, 3 h): **5/5 completed
    normally at 0.625–0.659** (mean 0.640) — the default-budget timeouts were
    budget truncation, not engine stalls.
- **terminal-bench-science** (8 tasks tested, 8 h agent budgets):
  - batch 1: dna 0.0 (ctrf 4/6), symbolic 0.0 (1/2), mendota 0.0 (3/4), neo
    0.0 (2/4), traffic unmeasured (agent 8 h timeout + verifier 1800 s timeout);
  - batch 2: mri 0.0 (5/8), reactor 0.0 (8/9; 5/18 scenarios 1.063–1.085×
    over the 1.06 productivity limit), tess 0.0 (8 h timeout; verifier
    candidate exceeded 150 s → ctrf 0/5).
- **Claude pairs** (same host/channel/model): long-horizon 5 tasks and
  TB-science 6 tasks (mendota/dna/symbolic/neo/mri/reactor) were **all
  same-failure → model-level**; `vuls` was sampling variance (codape 0.0 then
  1.0, Claude 1.0); traffic/tess were not paired.
- **Only one engine bug from the new datasets: #244** — a headless stream-json
  turn hung forever on an unanswered elicitation when stdin was at EOF
  (found by `symbolic-regression`), fixed and re-verified. Engineering fixes:
  #245 (wasmtime 50.0.5 security), #252 (keep the raw stream on aborted/timed
  out trials — verified live), #253 (TUI test flake + dependabot policy),
  #256/#257/#259 (retry-cancelled workflow). Released as **v0.3.2**.
- Host lessons: one harbor job at a time (concurrent jobs filled the 13 GB
  disk and spoiled one measurement); kiwano plan credit can be burned by a
  long Claude arm (a 377-step biped hit the 429 credit wall); on 2 cores in
  ignore mode some verifiers exceed their own timeout.

### Takeaway

The engine surface reachable through these benchmarks is nearly saturated: the
remaining failures are model capability (numeric precision, hidden
generalisation, long-horizon planning) or machine limits (budget, verifier
timeouts, registry reachability). Finding more engine defects needs **stressing
engine-specific paths** rather than repeating similar tasks, while capability
gains need **harness/agent-level improvements**.

## 2. How to continue testing and find codape defects

### A. Finish the remaining measurements

1. **TB-science remaining 18 tasks** (of 26 runnable, 8 tested): batches of 3
   (e.g. `sparse-network-assimilation`, `variable-star-vetting`,
   `eeg-erp-recovery`); 8 h per task. Pair only failures that look like engine
   anomalies (fast crash, hang, exception).
2. **long-horizon naturally-long tasks** (declared 10800–21600 s, no
   multiplier needed): `grammar-fuzz-coverage-hunt`, `poc-exploit-craft`,
   `apex-*`; optionally xb2 extended-budget for the remaining five
   default-timeout tasks.
3. **terminal-bench-2-1 sweep** (89 tasks, 83 at 1c/2G/15 min — cheap) and
   small swebenchpro / swe-bench-verified batches (look for edit/compile/
   hidden-test compatibility issues like `vuls`).
4. Optional: Claude pair for `tess-transit-vetting`; diagnose
   `traffic-flux-inversion`'s verifier timeout (2-core slowness vs incomplete
   artifacts).

### B. Stress engine-specific paths (highest defect yield)

1. **Compaction / context management**: GLM-5.3-flash has a 1M context and
   rarely triggers compaction; run near-miss / TB-science tasks with a
   128K–200K context model (or a smaller window) to exercise compaction,
   summary, rewind/checkpoint and resume.
2. **Long sessions and multi-turn interaction**: TUI multi-turn, `/resume`,
   checkpoints/rewind, daemon/WS multi-session concurrency, `--concurrent 2`
   when memory allows (B1 resize).
3. **Protocol and interruption edges**: early stdin EOF, mid-turn SIGTERM,
   network drop mid-stream, malformed SSE, 429/402/5xx, oversized tool output,
   continue-after-timeout. #244/#223/#224 all came from this class; synthetic
   stress tests are faster and more repeatable than benchmarks.
4. **Model/channel diversity**: different provider protocols (OpenAI /
   Anthropic / gateways), heavy-thinking models (max_tokens/stop_reason
   recovery), tool-call format differences.
5. **Engine feature surfaces** rarely used by benchmarks: subagents/Agent
   tool, hooks, plugins/mods, MCP, background tasks/cron.
6. **Environment limits**: terminal-bench-pro with a reachable mirror/proxy
   unlocks 198 tasks; B1 resize (4 vCPU / 8 GB) unlocks Tier C `auto` mode and
   concurrency.

### C. Operational discipline

- One harbor job at a time; ≥8–10 GB free disk before a batch; prune build
  cache and finished-task images by id afterwards.
- Watchers carry disk alarms; timeout trials now keep `codape-stream.jsonl`
  (#252) for liveness/loop scans; pair only anomalous failures.
- kiwano: ignore transient 429 bursts; `insufficient credits` is the quota
  wall (stop and rotate/wait).
- Record every batch and job id in
  [tb-campaign-2026-12.md](tb-campaign-2026-12.md); fixes go through small
  PRs plus a targeted re-run.

## 3. How to raise codape's capability

The failure profile is consistent: the model gets most of a task right but
misses precision/generalisation or runs out of time — the tools themselves are
not the problem. Improvements therefore sit at the harness/agent layer:

1. **Time and budget management**: half of long-horizon tasks hit the 90-min
   budget; automatic checkpoint+resume, remaining-budget awareness, or
   complexity-aware agent budgets (extended budget already raised 0.1667 →
   0.63+).
2. **Self-verification loop**: mri missed one strong family, reactor 0.3–2.5 pp
   on productivity, symbolic F1 0.506 vs 0.70 — let the agent run its own
   validation/cross-checks and iterate before submitting.
3. **Long-horizon planning and state keeping**: decompose, phase checkpoints,
   rewind/retry strategies, subagent parallel verification.
4. **Context management**: compaction quality, preserving key state (files,
   plan, verification results), memory.
5. **Prompt/tool polish**: in `vuls` the Claude arm made the smaller,
   interface-preserving change; codape's system prompt can reinforce minimal
   change, interface compatibility, and not rewriting existing tests.
6. **Measurement-driven**: a fixed 5–10 near-miss anchor set (an extended
   `regression5`) for A/B before/after every harness or prompt change.

## 4. Recommended next order

1. **long-horizon naturally-long batch** (3 tasks: `grammar-fuzz-coverage-hunt`,
   `poc-exploit-craft`, one `apex-*`) — cheap, long sessions, continues to
   find boundary problems.
2. **TB-science batch 3** (3 tasks) — 8 h long sessions, most likely to hit
   engine edges.
3. Interleave **compaction/context stress** (small-context model or window)
   and **synthetic interruption/protocol stress** (fastest path to
   engine-level bugs).
4. Record results in the ledger; pair a Claude arm only when a failure looks
   like an engine anomaly.
5. Longer term: B1 resize (4 vCPU / 8 GB) to unlock concurrency and Tier C
   `auto` mode; terminal-bench-pro once its registry is reachable.
