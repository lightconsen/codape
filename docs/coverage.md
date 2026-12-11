# Test Coverage

Code coverage is measured with [`cargo-llvm-cov`]. Run:

```bash
scripts/coverage.sh
```

The script runs `cargo llvm-cov` over the workspace and writes three artifacts
under `target/coverage/` (or the directory passed as the last argument):

- `lcov.info` — raw line coverage.
- `coverage.tsv` — per-crate hit/total lines.
- `summary.md` — the Markdown table below.

`scripts/coverage.sh --summary-only` regenerates the tables from an existing
`lcov.info` without rerunning the suite.

The tests run through `cargo llvm-cov nextest` when `cargo-nextest` is
installed, and fall back to `cargo test` otherwise. This is not cosmetic:
nextest gives every test binary a process group of its own, while `cargo test`
runs all of them inside one group shared with the caller. A test that signals a
child's process group, or that replaces `PATH` for the whole process, is
confined to its own binary under nextest; under `cargo test` it can reach the
rest of the run. CI installs nextest for this job so coverage measures the same
suite, under the same isolation, as the `Test` job.

Test-only code under `crates/*/tests/`, `benches/` and `examples/` is excluded
from the denominator. Unit-test code inside `src/` is still instrumented (and
counted); treat the numbers as a relative signal, not an absolute one.

## Targets

Advisory per-crate targets: **80% lines** for `core`, `cli` and `tools`, and
**65% lines** for the other workspace crates. The script prints a warning for
every crate below its target but always exits 0, so coverage does not block
local work.

CI runs the same script on every push and pull request (job `Coverage`):

- the workspace total is compared with the baseline recorded in this file, and
  the job fails when it drops more than `COVERAGE_DRIFT` (0.5 points) below
  that baseline. The floor therefore moves with the baseline instead of being
  a fixed number: with a fixed `COVERAGE_MIN` (85%) the project could drift
  down 1.9 points below the 86.9% baseline without CI saying anything. The
  same `COVERAGE_MIN` remains as a backstop for when the baseline line cannot
  be read, and it never raises the floor above `baseline − drift`;
- the `lcov.info` and the summary are uploaded as the `coverage-lcov`
  artifact;
- on a pull request from this repository, a sticky comment reports the total,
  the baseline and the delta, with the per-crate table.

Update the baseline below whenever the figure moves, so the delta on the next
pull request is meaningful.

**Why the total moved from 87.4% to 86.9% (2026-12-07).** Not a coverage
regression: the denominator changed. Coverage counts a module's tests when they
are an inline `#[cfg(test)] mod tests` and omits them when they sit in a
sibling `tests.rs` — `crates/cli/src/repl/tests.rs` has never been in the
report. Three files in this baseline (`engine/mod.rs`, `plugins.rs`,
`mcp_auth_tool.rs`) had their tests inline and moved them to `tests.rs`, which
took ~11,000 lines of almost-fully-covered test code out of the workspace
total. The remaining figure is the more meaningful one — it measures the
production code the tests reach — but it is measured against a denominator the
workspace still applies unevenly, since files with inline tests keep counting
theirs.

## Baseline — 2026-12-07

Workspace total: **130,401 / 150,104 lines = 86.9%**.

| crate | lines hit | lines | coverage |
|---|---:|---:|---:|
| agents | 2724 | 2997 | 90.9% |
| artifacts | 3316 | 3629 | 91.4% |
| bridge | 5265 | 5694 | 92.5% |
| cli | 19695 | 27489 | 71.6% |
| commands | 5465 | 5965 | 91.6% |
| config | 3130 | 3377 | 92.7% |
| core | 27670 | 30549 | 90.6% |
| events | 980 | 1060 | 92.5% |
| hooks | 3855 | 4177 | 92.3% |
| insights | 846 | 887 | 95.4% |
| mcp | 8181 | 9290 | 88.1% |
| memory | 4356 | 4632 | 94.0% |
| mods | 3293 | 3611 | 91.2% |
| other (evals and root sources) | 1352 | 1651 | 81.9% |
| plugins | 6164 | 7464 | 82.6% |
| server | 2641 | 3119 | 84.7% |
| telemetry | 4106 | 4335 | 94.7% |
| test-utils | 433 | 716 | 60.5% |
| tools | 13846 | 15611 | 88.7% |
| ui | 10993 | 11616 | 94.6% |
| workflow | 2090 | 2235 | 93.5% |

Below target at baseline:

- **`cli` 71.6%.** Two test-support binaries counted in the crate
  (`mock_anthropic_server.rs`, `static_anthropic_server.rs`) have no coverage of
  their own; excluding them raises the crate further. The remaining gap is
  concentrated in the TUI and startup paths — `repl/run_tui.rs`,
  `repl/pickers.rs`, `repl/tui.rs`, `repl/background.rs` — and in
  `orchestrator/session_setup.rs` and `orchestrator/commands.rs`,
  `interactive_e2e.rs` and `tmux.rs`.
- **`test-utils` 60.5%.** Test infrastructure rather than product code; it is
  exercised indirectly by the suites that use it, which line coverage of its
  own tests does not measure.

Other low-coverage source modules (≥100 lines):

| file | coverage |
|---|---:|
| `crates/tools/src/builtins/chrome/client.rs` | 2.5% |
| `crates/cli/src/ide_bridge.rs` | 42.4% |
| `crates/core/src/wire_adapter.rs` | 45.7% |
| `crates/cli/src/repl/run_tui.rs` | 45.7% |
| `crates/cli/src/repl/background.rs` | 47.0% |
| `crates/tools/src/builtins/lsp_tool.rs` | 47.4% |
| `crates/cli/src/repl/pickers.rs` | 49.9% |
| `crates/cli/src/repl/tui.rs` | 52.1% |
| `crates/cli/src/orchestrator/session_setup.rs` | 52.3% |
| `crates/cli/src/orchestrator/commands.rs` | 54.0% |

Coverage is not a correctness signal by itself. The safety-critical modules
(`permissions`, `permission_engine`, sandbox, hooks and compaction) are also
targeted by mutation testing and fuzzing; see the testing backlog.

[`cargo-llvm-cov`]: https://github.com/taiki-e/cargo-llvm-cov
