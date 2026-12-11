# SWE-rebench — plan

Status: **planned, not yet run.** Lowest-effort of the three new benchmarks:
codape already has the SWE-bench machinery, so this is mostly a dataset swap.

## What it is

[SWE-rebench](https://swe-rebench.com/) is a coding-agent leaderboard built on a
**rolling set of fresh, real GitHub issues**, with one organization running
every model itself in a standardized environment ([about](https://swe-rebench.com/about),
[method explainer](https://codepress.dev/benchmarks/swe-rebench)). The point is
to replace the static SWE-bench Verified 500 — whose issues are old enough to
sit in training data — with issues recent enough that contamination is unlikely.
Community comparisons frame results as **cost per resolved issue**, which is the
axis codape's cache-hit story competes on.

## Why codape should run it

- **It reuses what exists.** codape already runs SWE-bench Verified, Lite and
  Multilingual through
  [`run_swebench.py`](../../scripts/external-benchmarks/swebench/run_swebench.py),
  with a run history and a failure ledger in [benchmark.md](benchmark.md#swe-bench-run-history).
  SWE-rebench is the same task shape — a repo, an issue, a hidden test — so the
  runner, the adapter and the grading path carry over. The incremental work is
  pointing the runner at the fresh issue set, not building a harness.
- **It removes the contamination excuse.** The TB 0.1.1 campaign spent 31
  fixture patches separating "the agent failed" from "the dataset was broken".
  Fresh issues sidestep the stale-fixture half of that problem.
- **It probes a known weakness.** SWE-bench failures in the ledger include
  instruction-adherence misses (the agent fixed the named method but not the
  hidden contract). Fresh, varied issues are a broader sample of that failure
  class than the fixed Verified set.

## What we have to build

1. A loader for SWE-rebench's issue format into the existing SWE-bench runner
   (repo checkout at the issue's base commit, the issue text, the hidden test).
2. Confirm the grading contract matches SWE-bench's (fail-to-pass / pass-to-pass
   tests); if SWE-rebench grades differently, adapt the verdict mapping.
3. The same CI check discipline as the other adapters: a fault-injected check
   that the loader and verdict mapping do what they claim.

No new agent adapter is needed — codape runs as it does for SWE-bench.

## Run protocol

- **Binary**: pinned release (0.2.7+).
- **Pair attribution**: codape first; on a miss, Claude Code on the same issue
  and model. Same agent-vs-model split as [tb-codape-vs-claude.md](tb-codape-vs-claude.md).
- **Cost framing**: report cost per resolved issue alongside Pass@1, since that
  is how SWE-rebench comparisons are read and where codape's 97% cache hit is
  the argument.
- **Sample size**: a rolling set is large; start with a fixed, recorded subset
  (the way the TB lists pin 9/10/54 names) so a re-run is the same experiment.

## What a result would mean

- A resolution rate on fresh issues comparable to the Verified rate → the
  Verified number was not contamination-inflated.
- A sharp drop on fresh issues → the Verified score was partly memorization;
  record it honestly and investigate which task classes drop.
- A failure Claude passes → agent defect, into the ledger.

## Open questions

- Is the issue set + hidden tests downloadable for self-hosted runs, or is
  scoring submission-only? (Determines whether we can pair-run locally.)
- Does SWE-rebench publish the base commits and test patches, or only the issue
  text? The runner needs the former to grade.
- Which subset to pin for the first recorded run.

## Sources

- [SWE-rebench](https://swe-rebench.com/) · [about](https://swe-rebench.com/about)
- [Method explainer (CodePress)](https://codepress.dev/benchmarks/swe-rebench)
