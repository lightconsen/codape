# Contributing to Codape

Thanks for helping. This file covers the build, the test suites and review
expectations. The project has a single integration branch, `main`; open a pull
request against it from a topic branch. `main` accepts nothing else — the
ruleset rejects a direct push, maintainers included — so a change is mergeable
only once the checks listed in [`docs/verification.md`](docs/verification.md)
have passed on the pull request.

## Prerequisites

- Rust **1.97 or newer** (`rust-toolchain.toml` selects the stable channel).
- A C compiler and `pkg-config`: QuickJS (mods), ring and wasmtime build C
  code.
- **Linux**: `libdbus-1-dev`, `pkg-config` and `lld` (the workspace links with
  lld through `.cargo/config.toml`).
- **Windows**: the MSVC toolchain.
- Optional: `bubblewrap` on Linux for the filesystem sandbox (Landlock is used
  as the fallback); Seatbelt is built in on macOS.

## Build and test

```bash
cargo build --workspace --locked
cargo test --workspace --locked # full suite, roughly 4.3k tests
cargo fmt --all --check
cargo clippy --workspace --locked # warnings are reported, not denied (see below)
```

`scripts/build.sh` wraps the build and checks the toolchain and platform
prerequisites first. It builds the release profile by default and starts with
`cargo clean`; useful options are `--debug`, `--workspace`, `--no-clean` and
`--run -- <args>`.

Some suites need extra setup:

- `cargo test -p codape-cli --test interactive_e2e_tool` drives the TUI
  through a real PTY. Source `export_env.local.sh` first: it points at the
  repository's mock Anthropic server, so no API key is needed
  (`source export_env.local.sh`).
- The provider-backed E2E suites (`e2e_code_agent`, `e2e_equivalence`,
  `code_agent_benchmark`, `live_*`) replay committed LLM cassettes through the
  `llm-cassette` binary, so they need no key or network. After changing a
  suite's prompts or assertions, refresh its recordings once with
  `scripts/record-cassettes.sh --fresh`; see
  [`tests/README.md`](tests/README.md). A change to the *request* rather than
  the conversation — the output ceiling, a tool schema, the system prompt —
  needs no re-record: `--rekey` re-keys the existing recordings from the
  requests a traced replay asks for, and `--digests` refreshes the recorded
  system-prompt digests. Re-recording is for when the expected answers change.
- Platform-gated tests (`#[cfg(target_os = ...)]`) only run on their platform.
  CI runs the suite on Linux, Windows and macOS.

`cargo clippy --workspace` currently prints a backlog of pre-existing lints and
is **not** run with `-D warnings`; do not introduce new warnings in files you
touch. `cargo fmt --all --check` is required.

`scripts/verify.sh` runs the non-test checks and reports their current counts:

```bash
scripts/verify.sh audit        # cargo audit with .cargo/audit.toml ignores
scripts/verify.sh deny         # cargo deny: advisories, bans, licenses, sources
scripts/verify.sh licenses     # licence policy (the MPL-2.0 decision)
scripts/verify.sh clippy       # workspace clippy; prints the warning count
scripts/verify.sh rustdoc      # cargo doc --workspace --no-deps; warning count
scripts/verify.sh              # all four; logs under target/verify/
scripts/verify.sh --strict     # clippy/rustdoc warnings become failures
```

Audit and deny are strict (a new advisory or license fails). The clippy and
rustdoc backlogs are reported but do not fail unless `--strict` is passed.
`.cargo/audit.toml` and `deny.toml` keep the same reviewed advisory ignores;
update both together. Current counts, the advisory decisions and the open
MPL-2.0 question are in [`docs/verification.md`](docs/verification.md).

`scripts/coverage.sh` runs the workspace suite under `cargo llvm-cov` and writes
`target/coverage/lcov.info` plus a per-crate line-coverage table
(`target/coverage/summary.md`). When `cargo-nextest` is installed the tests run
through `cargo llvm-cov nextest`, so each test binary gets its own process group
instead of sharing one with the whole run. Test files under `crates/*/tests`,
benches and examples are excluded from the denominator. The advisory targets are 80% lines
for `core`, `cli` and `tools`, and 65% for the other crates; the script reports
them but does not fail the build. See [`docs/coverage.md`](docs/coverage.md) for
the current baseline and the lowest-coverage modules.

The remaining verification tools are scripts so a local machine, cron, a
self-hosted Linux runner or CI can run the same commands:

```bash
scripts/record-cassettes.sh --check     # metadata, staleness, size, secrets
scripts/record-cassettes.sh --backfill  # metadata for older recordings
scripts/record-cassettes.sh --rekey     # re-key recordings after a request-wide change
scripts/record-cassettes.sh --prune --dry-run
scripts/mutation.sh permission-engine   # cargo-mutants, bounded scope
MUTATION_TEST_FILTER=permission_engine::tests scripts/mutation.sh permission-engine
scripts/fuzz.sh 60                      # cargo-fuzz, 60s per target
python3 scripts/soak.py                 # 200-turn PTY soak
scripts/race-soak.sh                    # symlink/rename adversarial soak
scripts/install-smoke.sh                # real install.sh against a fake release
scripts/nightly.sh                      # orchestrate the checks above
```

`scripts/nightly.sh` defaults to coverage + cassette check + fuzz + soak and
leaves mutation off (`RUN_MUTATION=1` enables it); every step logs under
`target/nightly/<timestamp>/`.

Mutation testing and fuzzing need `cargo install cargo-mutants --locked` and
`cargo install cargo-fuzz --locked`; fuzzing also needs the nightly toolchain
(`rustup toolchain install nightly`). Neither is part of the normal test gate.
Mutation scopes, the current kill rates and the surviving-mutant triage are in
[`docs/mutation.md`](docs/mutation.md).

`scripts/publication-check.sh` scans tracked files and the history for
credentials and local-only files; it is a good check before sharing a branch.

## Mods and plugins

The in-process mod runtime lives in `crates/mods` ([`docs/mods.md`](docs/mods.md))
and the plugin system in `crates/plugins` ([`docs/plugins.md`](docs/plugins.md)).
Mods are user-installed JavaScript/TypeScript executed in-process on QuickJS;
tests that run them live beside the crates.

## File size

Keep a production file under 1,500 lines. Past that it is usually two files,
and the split is cheaper than the next reader's confusion. There is no CI
check for this: the workspace still carries files that predate the rule, and a
gate that starts red teaches people to ignore gates. The rule is for new code
and for anything you touch.

When a module outgrows one file, the layout is `<module>.rs` next to a
`<module>/` directory — the convention `crates/plugins` and
`crates/core/src/engine` already use. Put the tests in `<module>/tests.rs`:
a child module sees its parent's private items, so the split needs no change
in visibility and no assertion moves.

## Pull requests

- Keep a change focused; split unrelated work.
- Add tests for behaviour changes; the workspace suite must stay green.
- Use conventional commit subjects (`feat:`, `fix:`, `ci:`, `docs:`, …) and do
  not add attribution trailers.
- If the change touches `.github/workflows/`, say so in the description: the
  pusher needs a token with the `workflow` scope.
- CI also runs `cargo check --workspace --all-features`, so optional features
  (`keyring`, `hot-reload`, `wasm-runtime`) must compile.

## Security

Report vulnerabilities privately; see [SECURITY.md](SECURITY.md).

## License

By contributing you agree that your contribution is licensed under the Apache
License 2.0 (see [LICENSE](LICENSE)).
