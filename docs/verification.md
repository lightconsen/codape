# Verification Checks

The checks that are not part of `cargo test`: dependency advisories, licence
policy, clippy and rustdoc. All of them run through one script so a local
machine, cron, a Linux runner or CI issue the same commands.

```bash
scripts/verify.sh                 # audit, deny, licenses, clippy, rustdoc
scripts/verify.sh audit deny      # one or more named checks
scripts/verify.sh --lenient       # report clippy/rustdoc counts without failing
```

| Check | Command | Current state |
|---|---|---|
| `audit` | `cargo audit` with `.cargo/audit.toml` | **0** unignored advisories |
| `deny` | `cargo deny check` | advisories, bans, licences, sources all pass |
| `licenses` | `cargo deny check licenses` | passes; reports `nucleo-matcher` (MPL-2.0, accepted) |
| `clippy` | `cargo clippy --workspace --all-targets` | **0** warnings, 0 errors |
| `rustdoc` | `cargo doc --workspace --no-deps` | **0** warnings, 0 errors |

Logs and a summary go to `target/verify/`. `scripts/nightly.sh` runs
`verify` by default (`RUN_VERIFY=0` disables it).

`cargo test -p codape-cli --test real_session_corpus` replays real recorded
sessions through compaction, loop detection and the transcript store when the
machine has them (`~/.claude/projects`, or `CODAPE_REAL_SESSIONS_DIR`); without
a corpus it reports that and passes, which is what CI does. See
`tests/README.md`.

## The CI gate

`.github/workflows/ci.yml` runs the same checks on every push and pull
request (branch protection decides which of them must pass before a merge;
this table is what they check):

| Job | What it enforces |
|---|---|
| `fmt` | `cargo fmt --all --check` |
| `cassettes` | `python3 scripts/cassette_tool.py check --strict` (metadata, size, staleness, credentials; runs in seconds) |
| `benchmark-reporting` | `python3 -I scripts/external-benchmarks/check_reporting.py` — the three external runners' transcript parsing, on synthetic `result` frames. The runners themselves need Docker, network and paid tokens and are not in CI, so this is the only thing that would catch one of them reading the wrong frame. It also holds the 0.2.18 adapter's provenance: `version` is the release tag whose tarball the install script downloads, and the adapter wrote it into `codape-run.json` even for a `--codape-binary` run — on an arm64 host the only way to run that arm at all, since the pinned release is x86_64. Every such trial named a version it never executed. The pin is now dropped for a local binary (and the tag not handed to the template), kept for an explicitly named build, and kept for a release run; fault-injected, the pre-fix adapter fails two assertions |
| `benchmark-fixtures` | `python3 -I scripts/external-benchmarks/fixture_patches.py self-test` — the script that repairs the Terminal-Bench grading fixtures, against a synthetic dataset. An anchor that no longer matches, or matches twice, is how a fixture repair rots into a wrong score, and the run that would show it costs Docker and hours |
| `benchmark-harbor-runner` | `python3 -I scripts/external-benchmarks/check_harbor_runner.py` — the argv `terminal-bench/run-harbor.sh` would build for a 4.1 arm, with a stand-in for `harbor` so nothing is downloaded or billed. The script replaced one that lived on a benchmark host and nowhere else, which is why its local-binary switch could be spelled `CODPE_LOCAL_BINARY` — one letter short, unreachable, and seen by no review — through an entire 108-trial sweep. Four assertions correspond to defects a paid run would report as something else: a model the gateway rejects mid-trial (`Generation.ModelNotInGo`, a container and twenty minutes to discover), `--version` passed beside `--binary` (the adapter keeps an explicit version there, so the trial would be stamped with a release it did not run — the provenance defect the adapters were just fixed for, reintroduced by the runner), a credential reaching the command line where `ps` would show it (the hostile-value case, because a value with no metacharacter passes whether or not `shlex.quote` is there), and a task list whose blank lines or comments silently become tasks. It also pins the four shipped lists to 9, 10, 2 and 54 names, since a re-run against a different set is not the recorded experiment. Concurrency and resource policy are asserted too, because both change results rather than only the clock: `-n` defaults to `getconf _NPROCESSORS_ONLN` and the check compares it against its own independent reading of the host, since comparing the announced number against the argv alone passes for any constant smaller than the machine (a fault that did pass the first version). `--resources` is asserted the other way round: the default `auto` must appear as an announcement and **not** as `--cpus/--memory` flags, because that is how the 54-task baseline was launched, while `ignore` must reach Harbor as both flags, since that is Part 1's policy and the one a task can only be given by opting into. Fault-injected ten ways — each reaches a named failure, and an empty `ALLOWED_MODELS` was rejected as a fault because it refuses everything and proves nothing. The check executes the script through its own shebang rather than with `sh`: the first version used `sh`, which passed on macOS (whose `/bin/sh` accepts arrays) and failed on Ubuntu, where `/bin/sh` is dash |
| `benchmark-host-scripts` | `python3 -I scripts/external-benchmarks/check_host_scripts.py`, plus `shellcheck -S warning` on both scripts. They run on a rented machine, once, before it is thrown away — the same setting that let the 4.1 runner live on a host and nowhere else. `install-benchmark-host.sh` is walked by its own `--dry-run`, which must reach every section (`preflight`, `packages`, `docker`, `repository`, `harbor`, `checks`, `images`, `left for you`) on a host that is deliberately not the target: a version that exited at the first fault would leave the Docker install and the Harbor pin reviewed by nobody. The installer's `problem()` mechanism exists for that reason — each fault is counted and the dry run returns 1 at the end, so the same command is usable as a pre-rental check. Three assertions encode traps that each cost a sweep: Docker must come from `download.docker.com` with `dpkg --print-architecture` (Ubuntu 20.04's `docker.io` is 20.10 and its `build` has no `--file`, which Harbor passes on every trial, so the trial dies before the agent starts and reads as "the agent never ran"); the version gate must compare a *major* number (`docker --version` prints `Docker version 29.4.0, build …`, which does not compare); and the image check must pull `harborframework/terminal-bench:hello-world` rather than `alpine`, because a registry mirror can refuse those digests while serving alpine, which is a very expensive way to learn it. The dry run shows the fresh-host Docker branch even when the machine running it already has Docker — otherwise the only commands a reviewer ever sees from that step are from a host that skips it, and the Ubuntu-repo trap gets past review. `measure-host-speed.sh` is driven through a stand-in `curl` on `PATH`, which tests the plumbing from curl's `-w` report to the printed verdict rather than re-implementing the arithmetic: 5 KB/s must be called out as exceeding the 2160 s setup budget, 20 MB/s as adequate. Upload is asserted to report "not measured" without `--upload-url`, because a POST publishes whatever it sends. A `--dry-run` must not write `--json`: a file of zeroes is indistinguishable from a measured zero later. Neither script may assign or export a credential name, asserted by source scan, since both run before a key exists. Fault-injected nine ways — Ubuntu-repo Docker URL, `die` instead of `problem`, a hardcoded `aarch64` message, an unpinned harbor, a skipped dry-run Docker branch, a dropped package, a wrong setup-budget threshold, a JSON write in the dry run — each reaches its named failure. Two initially passed and were fixed rather than accepted: the architecture message was checked in either spelling (so a hardcoded `aarch64` passed on an arm64 Mac — it now compares against `uname -m`), and the Docker-repo assertion had been deleted while re-adding it, so the check was green against a mauled script. The CI job runs on `ubuntu-latest`, where the installer's preflight passes and the Linux branches at least parse and print; the architecture fault cannot fire there and is asserted in source instead |
| `benchmark-sweep-analysis` | `python3 -I scripts/external-benchmarks/check_sweep_analysis.py` — the sweep comparison's verdicts, on synthetic job directories. This was the one instrument in `scripts/external-benchmarks/` with no check behind it, and it had gone wrong in the worst possible direction: it compared every finished trial, Harbor grades a trial that never reached the model, and the Claude arm's weekly quota ran out on 30 of 45 — so it printed **`codape 26, claude 3`** for a sweep whose documented reading is a tie, with the 30 quota walls counted as losses for the arm that was never measured. It now prints `codape 5, claude 3, tie 6, unmeasured 31`. The check drives three cases a paid sweep cannot isolate: a quota wall must be `unmeasured` and never a win, a trial that reached the model but was never graded must not tie one that was, and the pass rate must divide by graded trials only — the direction that made the arm look worse the more of its runs the gateway killed. Fault-injected: against the pre-fix analyzer all nine assertions fail |
| `benchmark-harbor-agent` | `python3 -I scripts/external-benchmarks/check_harbor_agent.py` — the Harbor adapter's ATIF conversion, its one-step-per-turn boundary, its provider-prefix stripping, its `MODEL_CONNECTION`/`base_url` pairing, its run deadline, the `prompt_tokens` sum (uncached + cache read + cache write), and the four inputs the 2026-11-25 sweep showed it was not handing the agent: the task's MCP servers, the task's skills directory, a price table, and `--verbose-tool-input`. The boundary check is the one a single-turn fixture cannot make: Codape emits `result` once per *session*, so an adapter that flushed only there recorded a 300-turn run as a single step (a real trial: 306 tool calls under one step), and the trajectory was unreadable for the per-turn analysis it exists to serve. Harbor is stubbed when absent, so this is a shape check in CI; with harbor installed the same script validates the document through harbor's real pydantic models and drives the MCP mapping through `harbor.models.task.config.MCPServerConfig`. The deadline checks are the ones a paid run cannot report cheaply: the default must impose no wall clock (every 4.1 task declares an 8-hour budget, so a fixed ceiling shorter than that scores unfinished work as wrong), a configured one must leave the exec transport room to record the exit status, and an `interrupted` result frame must raise `AgentTimeoutError` rather than return as the agent's answer. Every assertion here corresponds to a defect that a paid benchmark run would have reported as "the model is weak"; the prerequisite check comes from one that a real container did report, as a trial that could not start, and the MCP check from another that did: Harbor rejected `medical-claims-processing` in `_validate_agent_capabilities` because the adapter declared no MCP capability. The skills check comes from the same gate rejecting `cumulative-layout-shift`; it asserts a *conditional symlink* rather than a copy, because Harbor raises on the declared path whether or not the directory exists, and because the directory form of a skill loses its siblings when copied. Fault injection is the standard here — removing any of the four makes the check fail — because a check that passes against the broken version is the only failure mode this file cannot otherwise report. A `capability_coverage` pass then closes the class rather than the two instances: it pairs every field on the declared `AgentCapabilities` with the code that honours it and fails on a claim with nothing behind it, so the *next* gate Harbor grows is a red check instead of a lost trial. Its list of deliberately-absent capabilities (`resume`, `handoff`, `native_config`, …) is asserted not to intersect the claimed ones. Each check group runs through `run_check`, which turns a raise into a named failure (`skills raised AttributeError: …`) rather than a traceback: an uncaught one aborts the file at that line, so every later group never runs and the report names the call site instead of the contract the adapter broke. `failure_is_attributable` is the one check that exists because the *result* is unreadable rather than wrong: Codape emits `error_during_execution` from three unrelated paths, so a failed trial whose frame's `error` string is dropped cannot be diagnosed after the fact at all — the 2026-11-25 sweep produced four such trials and could name the cause of none. It drives one failed and one clean result frame through `_record` (with the trajectory write stubbed, because the model stub deliberately has no `model_dump_json` to stringify) and asserts the failed run's `metadata` carries its `error` while the clean run's does not invent one. `local_binary_identity` closes the other half of the same question — *which binary produced this score* — and it was wrong in the same direction as the sweep comparison: `version` is the release tarball to download, and the adapter passed it through even for a run given `binary_path`, so a trial built from the working tree would have been recorded as `v0.2.2`, the release it never executed, in the field the two sweep documents read to establish provenance. The pin is now dropped for a local binary (Harbor then asks the container through `get_version_command`), an explicitly named build keeps its `version=`, the release path keeps its pin, and the trial's metadata carries `local_binary` because two builds of one commit report one crate version. Fault-injected: against the pre-fix adapter four assertions fail. The stub's `BaseInstalledAgent.__init__` also mirrors Harbor's `skills_dir` parameter: a stub that omits it does not fail the way Harbor would, it fails with an `AttributeError` that says nothing about the contract |
| `retry-filter` | `python3 scripts/check-retry-filter.py` — the selector in `scripts/retry-filter.jq`, which decides whether a red `main` gets automatically re-run, driven against eight job-list cases. Two of the ways it can break are silent: too narrow and the workflow reports "nothing to retry" while a cancelled job sits there (what happened on run `48535469123`, where the selector named `Test`/`Coverage` and the cancelled job was `Test (macOS plist carrier)`); too wide and a genuinely failed test gets a free second chance, which is how a red suite becomes a flake nobody reads |
| `unsafe-allowlist` | `python3 scripts/check-unsafe.py` — every file that opts out of the workspace `unsafe_code` deny has a reviewed line in `scripts/unsafe_allowlist.txt` |
| `protocol-schema` | `python3 scripts/check-protocol-schema.py` — both committed wire contracts equal the code that generates them: `schemas/protocol-v1.json` (a stream-json host's contract, from `codape-events`) and `schemas/daemon-ws-v1.json` (a daemon client's, from `codape-server`). The same guards run as unit tests in each crate; the CI job runs them through the binaries, so the shipped command and the committed file cannot drift apart | The same job runs `scripts/check-conformance-vectors.py`, which re-derives the tolerant-reader rules over `sdks/conformance/stream-json-v1.json` — the fixture both SDK suites replay — so a vector cannot claim a rule its own expectations break, answer a request id no frame asked, or press a button no element tree contains |
| `sdk-typescript` | `sdks/typescript`: `npm ci`, `python3 scripts/gen-sdk-types.py --check` (the committed frame types equal the committed schemas), `tsc --noEmit`, then `npm test` with `CODAPE_SDK_REQUIRE_E2E=1`. Node runs the TypeScript itself, so there is no build to cache; the suite covers the wrapper against a scripted agent **and** against the built `codape` talking to the static Anthropic-compatible provider — for both transports: the subprocess turn and its approvals, and a real `codape serve` reached through the state file it writes (version agreement, a served query, a permission answer recorded, an elicitation, reattach plus the `session busy` refusal, resuming a transcript, and a mod button press) — with a missing binary failing the job rather than skipping, so the job cannot go green by not driving anything |
| `sdk-python` | `sdks/python`: the subprocess transport is standard-library-only, and the daemon transport sits behind `[daemon]` (websockets), which the job installs so the daemon suite runs rather than skipping — `python3 scripts/gen-sdk-types.py --check` (both SDKs derive from the same committed schemas, which is what stops them describing the wire differently), the wrapper against a scripted agent, then the real-binary suites under `CODAPE_SDK_REQUIRE_E2E=1`: subprocess turns and approvals, plus a `codape serve` reached through its own state file (version agreement, served query, permission recorded, elicitation, reattach and the `session busy` refusal, an unknown id starting fresh, resume, `no_mods`, and a mod press answered) |
| `site-version` | `python3 -I scripts/check-site-version.py` — `site/src/data/site.ts`'s `VERSION` equals `crates/cli/Cargo.toml`'s, and nothing else under `site/src` spells a version out. The bump to 0.2.3 is what showed the gap: the landing page had no reason to appear in a change that edits twenty-one manifests and a lockfile, so it would have kept advertising the previous release indefinitely, and the terminal animation carried a second copy of the string. Fault-injected both ways — restoring the stale constant fails one assertion, and re-hardcoding the animation's line fails the other |
| `cross-check-musl` | `cargo check --workspace --target x86_64-unknown-linux-musl` — the release matrix's musl target, whose libc differs from glibc in ways a gnu build cannot see |
| `ssh-integration` | a throwaway `sshd` on a high port, then `cargo test -p codape-bridge --test ssh_spawn` — the SSH spawn path against a real server |
| `clippy` | `cargo clippy --workspace --all-targets -- -D warnings` (the backlog is zero, so a warning fails) |
| `msrv` | `cargo check --workspace` on **1.97**, the `rust-version` the crates declare. Compiling only: the claim is that a consumer on that toolchain can build the workspace. Nothing checked it before, so the declaration was unverified |
| `test` | `cargo nextest run --workspace --no-fail-fast` on Linux; the macOS plist carrier and the live benchmark replay run in `test-macos`, the Windows runtime sandbox tests in `test-windows`, and the SSH spawn path in `ssh-integration`. `e2e_result_usage` covers the `result` frame a benchmark reads: it runs the real binary against the static provider and asserts `model_ms`/`tool_ms` split the turn — including a turn that calls a tool, because a `tool_ms` of zero is also what a tool-timing measurement that never runs would report |
| `doctests` | `cargo test --doc --workspace` — `nextest` does not run doctests, so a doc example that stops compiling is caught here rather than by a reader |
| `coverage` | `scripts/coverage.sh`; the floor is the baseline in [coverage.md](coverage.md) minus 0.5 points (so it moves when coverage improves), with an 85% backstop for when the baseline cannot be read; uploads `coverage-lcov` and comments the total, baseline and delta on pull requests |
| `doc` | `cargo doc` with `RUSTDOCFLAGS="-D warnings"` |
| `audit` / `deny` | `cargo audit`, `cargo deny check licenses bans sources` |
| `Nightly Soak & Fuzz` | scheduled: `scripts/soak.py`, both race soaks, `scripts/fuzz.sh` |
| `Release` workflow `smoke` | the published archives unpack to a binary that runs (`--version`) and contain the file they are named for |

The toolchain is pinned in `rust-toolchain.toml` and named in the workflow
files. Bump both together: a floating stable would let a new release's lints
fail a pull request for reasons unrelated to the change.

## What must pass before a merge

The `main` ruleset (`protect-main-2026`) requires these checks:

| Required check | Job |
|---|---|
| `Format` | job `fmt` |
| `Cassette metadata` | job `cassettes` |
| `Clippy` | job `clippy` |
| `MSRV (1.97)` | job `msrv` |
| `Test` | job `test` |
| `Doctests` | job `doctests` |
| `Cross-check (musl)` | job `cross-check-musl` |
| `Cross-check (Windows)` | job `cross-check-windows` |
| `Test (Windows runtime)` | job `test-windows` |
| `Test (macOS plist carrier)` | job `test-macos` |
| `SSH spawn (real sshd)` | job `ssh-integration` |
| `Coverage` | job `coverage` |
| `Docs` | job `doc` |
| `Security Audit` | job `audit` |
| `License & Dependencies` | job `deny` |

Names are matched on the job's `name:` field, not its key in the YAML, so
renaming a job breaks the gate until the ruleset is updated — check both when
renaming one. The checks are loose: the branch does not have to be up to date
with `main`, so an unrelated merge does not force a full rebuild.

`pull_request` has **no** `paths-ignore`. A required check that is never
reported does not count as passing — it stays "Expected" — and a workflow
skipped by a path filter reports nothing at all, so a documentation-only pull
request would be unmergeable. A job that does run and is skipped by its own
`if:` does report success and satisfies the gate, which is why the nightly,
live-provider and release-build jobs can stay conditional. `push` keeps the
filter; after such a pull request merges, the commit does not need testing
again.

The rule also applies to a push to `main`, so every change — including a
maintainer's — goes through a pull request. That is the point: the checks are
what `main` means to be built from, and a direct push would be a commit nobody
had to wait for. An organization administrator still has one escape hatch, and
only one: bypassing the checks when *merging* a pull request, which is recorded
in the pull request and the audit log. A push to `main` with no pull request is
refused outright.

Every `cargo` invocation that resolves dependencies passes `--locked`, so CI
builds the dependency graph committed in `Cargo.lock`. Without it a pull
request that edits a manifest but not the lockfile would be tested against a
freshly resolved graph that no one reviewed and that the repository does not
contain. The exceptions are the steps that cannot lock: `cargo fmt` takes no
`--locked`, and `cargo audit` and `cargo deny` read `Cargo.lock` directly.

## Advisories

`.cargo/audit.toml` (cargo-audit's fixed location) and `deny.toml` carry the
same reviewed ignore list. Update both together.

| Advisory | Crate | Why it is ignored |
|---|---|---|
| RUSTSEC-2024-0320 | `yaml-rust` | optional syntect feature; not compiled, but Cargo.lock records it |
| RUSTSEC-2025-0141 | `bincode` | syntect's dump format; unmaintained, no known vulnerability |
| RUSTSEC-2026-0370 | `zvariant` | zbus 5 stack used by keyring's Secret Service store; no patched version |
| RUSTSEC-2026-0371 | `zbus_names` | same stack |
| RUSTSEC-2026-0372 | `zvariant_derive` | same stack |

`zstd` (RUSTSEC-2026-0391/0398/0403/0410) was removed by disabling wasmtime's
default `cache` feature: Codape never configures a wasmtime cache, so the
dependency was unnecessary.

RUSTSEC-2026-0422/0423/0424 (`wasmtime`, published 2026-10-29) are fixed by
upgrading wasmtime to 50.0.1 rather than being added to this list — they are
not ignored.

Both checks fall back to the cached advisory database when GitHub is
unreachable, and say so in the log; a *finding* still fails the run.

## Licence policy

`deny.toml` allows `MPL-2.0` for `nucleo-matcher` (file-level weak copyleft,
used unmodified). **Accepted by decision on 2026-10-28.** The obligation is to
publish modifications to MPL-covered files; there are none, and the crate is
used as a normal Cargo dependency. GPL/AGPL remain denied.

`scripts/verify.sh licenses` prints the MPL-2.0 dependency each run so the
allow entry cannot silently widen to another crate; adding a second MPL
dependency is a policy decision, not a config edit.

## Clippy and rustdoc

Both are clean, and `scripts/verify.sh` now fails on any warning. The
workspace lints in `Cargo.toml` allow a small, documented set of lints whose
suggested rewrite is worse than the code (`assert_is_empty`,
`significant_drop_tightening`, `option_if_let_else`,
`cast_possible_truncation`, `type_complexity`, `needless_pass_by_value`).

`unsafe_code` is denied for the whole workspace, which is the strongest form
the lint has — and the easiest to lose: a file that starts with
`#![allow(unsafe_code)]` compiles its `unsafe` blocks with no warning and
nothing in the build says the deny was switched off. Seven files do that, each
for a reason the platform API forces (raw Win32, `pre_exec`, `setrlimit`,
`fcntl(F_GETPATH)`). `scripts/check-unsafe.py` reads `scripts/unsafe_allowlist.txt`
and fails when a file opts out without a line there, or when the list keeps a
line for a file that no longer needs it. The CI job `unsafe-allowlist` runs it,
so the deny stays a claim the build can check rather than one a doc comment
makes.

Two more are `warn` rather than `allow`, so new code cannot quietly grow the
problem:

- `await_holding_lock` — a production `std::sync::Mutex` held across an
  `.await` is the deadlock the lint exists to catch. The handful of tests that
  hold one on purpose (to serialise `PATH` mutation) carry a file-local
  `#![allow]` with the reason next to it.
- `too_many_lines` — the threshold is 400 lines (`clippy.toml`). The three
  functions still over it (`run_tui`, `select_tools` in the cassette fixture,
  and the config-extension command table) carry a site-local `#[allow]` saying
  why they have not been split yet. Before this was an `allow`, `run_tui` grew
  to 1,834 lines without a single warning.

## Keeping it clean

`scripts/verify.sh` fails on a clippy or rustdoc warning, so a new one is a
regression rather than a number nobody reads. Two things are deliberate:

- A small set of lints is allowed at the workspace level for a recorded
  reason (see the comment in `Cargo.toml`). Each is a lint whose suggested
  rewrite is worse than the code it replaces, not a warnings count being
  hidden.
- A site-specific `#[allow]` carries a comment saying why the lint does not
  apply there (a `#[non_exhaustive]` struct, a shell string that looks like a
  format argument, a lock held across an await in a test).

Do not add `#[allow]` at module scope to make the count smaller; fix the lint
or record a reviewed exception next to it.
