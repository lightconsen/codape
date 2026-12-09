# FrontierCode 1.1 — plan

Status: **planned, submission-based.** Unlike DeepSWE and SWE-rebench this is
not a self-hosted pair-run; it is a leaderboard entry. Treat it as a visibility
play *after* codape has a credible Terminal-Bench 4.1 number, not as a first
diagnostic.

## What it is

[FrontierCode 1.1](https://cognition.com/blog/frontier-code-1.1) (Cognition) is
**150 private software-engineering tasks** — a "Main" set of 100 and an
"Extended" set of all 150 — grading **production-quality code against functional
and review standards**, not just a passing test. The 1.1 revision tightened the
methodology to separate legitimate internet use from unfair use
(anti-contamination / anti-cheating). It is run via the open-source **Stirrup**
reference harness and published on [Cognition's board](https://cognition.com/frontiercode);
[Artificial Analysis](https://artificialanalysis.ai/evaluations/frontiercode)
also runs it. Aggregator scores disagree (different effort/fallback configs and
Main-vs-Extended splits), so the official board is the reference.

## Why codape should run it

- **It grades the exact weakness TB exposed.** codape's `payments-pipeline-fix`
  trial ended `subtype: success` while missing a latency gate — the agent
  believed it was done without verifying the implicit acceptance bar.
  FrontierCode's **review standard** is precisely that bar: code that passes a
  test but would not pass review scores zero. It is the sharpest available probe
  of codape's self-verification gap.
- **Prestige.** Cognition (Devin) runs it; a credible entry is a second
  leaderboard alongside TB 4.1, and a constituent of the
  [Artificial Analysis Coding Agent Index](https://artificialanalysis.ai/agents/coding-agents).

## Why it is not a first move

- **Private tasks + submission model.** We cannot freely pair-run codape vs
  Claude on the same task the way the TB methodology requires; the tasks are not
  a downloadable set we control. Attribution is therefore weaker — a low score
  is harder to split into agent-vs-model without the paired control.
- **Effort.** Standing up Stirrup with codape as the agent is real adapter work,
  spent on a board we enter once rather than a diagnostic loop we iterate.

So: finish TB 4.1, get a number worth publishing, then enter FrontierCode.

## What we have to build

1. A Stirrup adapter exposing codape as the agent (same shape as the Harbor
   adapter: drive `codape -p --output-format stream-json`, convert frames to
   Stirrup's trajectory, map the terminal `result` to their verdict).
2. A submission package meeting Cognition's format (agent identity, model,
   harness pins, trajectories for the graded trials).
3. The integrity discipline the board expects: trajectories for passing trials,
   no artifacts planted to satisfy a verifier (the TB 4.1 judge lesson).

## Run protocol

- **Binary**: pinned release (0.2.7+); the submission records the exact build.
- **Self-check before submit**: because we cannot pair-run, run codape's own
  review pass on each produced artifact before submitting — the same
  "re-read the instruction, run the tests" behavior the operating note demands.
- **Main vs Extended**: decide which set to enter and record it; do not mix.

## What a result would mean

- A score near the TB 4.1 rate → the review bar is not the binding constraint;
  codape's gap is task difficulty, not verification.
- A score well below TB 4.1 → the **review standard** is where codape loses
  points, confirming the self-verification defect as the top optimization
  target (ahead of raw capability).

## Open questions

- Submission cadence and whether re-submission after a fix is allowed.
- Whether Stirrup accepts an arbitrary agent or expects a specific interface.
- Which model the entry runs on, and whether the board normalizes by model.

## Sources

- [FrontierCode 1.1 (Cognition blog)](https://cognition.com/blog/frontier-code-1.1)
- [Cognition leaderboard](https://cognition.com/frontiercode)
- [Artificial Analysis evaluation](https://artificialanalysis.ai/evaluations/frontiercode)
