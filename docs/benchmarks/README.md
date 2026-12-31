# Benchmarks

External coding-agent benchmarks codape runs or plans to run, and what each has
found. The cross-benchmark failure ledger and the SWE-bench / ProgramBench run
history live in [benchmark.md](benchmark.md).

## Run records

| Doc | Benchmark | State |
|---|---|---|
| [terminal-bench.md](terminal-bench.md) | Terminal-Bench 0.1.1 (classic harness) | 73/75 best-of-runs; run history + fixture patches |
| [tb-harbor-4.1.md](tb-harbor-4.1.md) | Terminal-Bench 4.1 on Harbor | 13/54 internal sweep; the near-miss and `error_during_execution` analyses |
| [tb-campaign-2026-12.md](tb-campaign-2026-12.md) | TB 4.1, Codape 0.2.5 vs Claude Code | December campaign; three engine defects found and fixed |
| [tb-codape-vs-claude.md](tb-codape-vs-claude.md) | TB 4.1, same-model head-to-head | the nine-task pair; the ~98%-reasoning finding |
| [benchmark.md](benchmark.md) | SWE-bench, ProgramBench, cross-benchmark ledger | run histories + the failure ledger |
| [summary.md](summary.md) | all benchmarks | consolidated testing status, next-test plan, and capability notes (2026-12-24) |

## Plans (not yet run)

| Doc | Benchmark | Why |
|---|---|---|
| [mcp-ab-plan.md](mcp-ab-plan.md) | MCP probe + anchor A/B plan | targeted MCP-path probe and fixed-anchor capability/agent A/B regression (2026-12-31) |
| [deepswe.md](deepswe.md) | DeepSWE (Datacurve) | long-horizon probe of the compaction / stall / thinking-budget hardening |
| [swe-rebench.md](swe-rebench.md) | SWE-rebench | fresh-issue SWE, reuses the existing SWE-bench runner; lowest effort |
| [frontiercode.md](frontiercode.md) | FrontierCode 1.1 (Cognition) | submission-based visibility play; grades the self-verification gap |

The internal eval hill-climb loop (`evals/`) is documented in
[../evals.md](../evals.md); it is tooling, not an external benchmark, and stays
in `docs/`.
