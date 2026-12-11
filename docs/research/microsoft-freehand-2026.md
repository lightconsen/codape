# Microsoft Freehand — reading notes and comparison

- **Repo**: <https://github.com/microsoft/FreeHand> (MIT, Python 3.10+, created 2026-11-17)
- **Paper**: Zeng et al. "Freehand: The Bitter Lesson Comes to Agent Harnesses". arXiv:2612.02442, 2026-12-01. <https://arxiv.org/abs/2612.02442>
- **Project page**: <https://microsoft.github.io/FreeHand/>
- **Notes dated**: 2026-12-07
- **Compared against**: this repository (Codape). The comparison lands in
  [section 5](#5-verifiable-comparison-checklist), where every file:line can be checked directly.

> **In one line**: Microsoft is publicly and quantitatively arguing that your harness is too heavy,
> naming Codex, Claude Code, Gemini CLI, OpenCode, Pi and DeepSeek Harness. The trustworthy core
> is not "the minimal harness wins" but "**handing a decision back to the model only works if you
> hand back the lever with it**".

Freehand is the sixth project in Microsoft Research's **AgentOpt series** (after SkillLens,
SkillOpt, Resource2Skill, EnvOpt and EvalOpt). 3.7k stars in 20 days.

---

## 1. The paper's framing

### Three axes (the most useful structure in the paper)

Every turn of an agent loop answers three questions, and mainstream harnesses answer all three in
advance:

| Axis | Question | Mainstream | Freehand |
| --- | --- | --- | --- |
| **A1 strategy** | what to do next | prescribed workflows + runtime reminders | no rules at all |
| **A2 execution** | how to act, and how long to wait | fixed tool suite + fixed timeouts | one `bash`, model sets the timeout |
| **A3 memory** | which evidence carries into the next turn | threshold-triggered auto-compaction | `transcript.json`, edited by the model |

The paper's central hypothesis: **a preset pays off only while the errors it prevents outweigh
the correct adjustments it blocks.** A preset is fixed before the task begins, while the model
decides with evidence the task produces along the way (an error message, a test result, an
estimate of how long a job will run). As models get better at using that evidence the balance
flips — **the same workflow, tool set or compaction rule stops catching mistakes and starts
overriding better decisions, while still charging its overhead in tokens and turns at every step.**

### The mechanism audit (Appendix A) — an unusually useful public good

| Harness | Static prefix | Tools | Default compaction |
| --- | --- | --- | --- |
| Codex CLI | ~15.1K | 23 | auto-summarize at 90% of window |
| Gemini CLI | ~9.5K | 16 | threshold compression + output masking |
| Claude Code | ~8.5K | 22 | auto-summarize + old tool-output clearing |
| DeepSeek Harness | ~6.5K | 34 | middle-prune tool output over 8,192 chars + summarize at 80% |
| OpenCode | ~5.2K | 10 | summarize on overflow + retain a recent tail |
| Pi | ~1.2K | 4 | auto-summarize at window−16,384 |
| **Freehand** | **~0.35K** | **1** | **the model manages it** |

Method: for open-source repos, trace entry points through prompt assembly, tool registration,
scheduling, observation truncation, loop continuation and history compaction; for proprietary
distributions (Claude Code, Copilot CLI), inspect official releases and capture isolated outbound
API payloads. The paper separates verified implementation facts from causal performance claims.

> A side note: its captured list of Claude Code's 22 active built-in tools — `Agent, Bash,
> CronCreate/CronDelete/CronList, Edit, EnterWorktree/ExitWorktree, ListAgents, Monitor,
> NotebookEdit, Read, ReportFindings, ScheduleWakeup, SendMessage, Skill, TaskStop, ToolSearch,
> WebFetch, WebSearch, Workflow, Write` — matches the live tool surface of a current session,
> down to the `AskUserQuestion / EnterPlanMode / ExitPlanMode` that SDK stdio adds. The audit is
> accurate.

### Main results

11 settings (5 benchmarks × 3 frontier model families), **highest score and lowest cost in every
single one**, and fastest on average. Mean over ten settings: **63.2%** vs first-party **58.4%**;
**$3.23/task vs $6.70, 49% lower**, +5.1pp on average (up to +7.9pp on OSWorld Astra).

Statistics: task-level paired permutation tests plus two-level cluster bootstrap, **p < 0.001**;
191 rounds, cross-round SD 0.2–4.0pp; runtime is normalized across host hardware, concurrency and
API speed drift, and corroborated by an independent 5-way same-machine lockstep rerun.

---

## 2. The three ablations — the most credible part of the paper

All three are single-variable substitutions **inside the same Freehand loop**, not cross-runner
comparisons.

**① Remove context self-management** (replace it with 90%-threshold auto-compaction)

| | self-managed | threshold compaction | cost |
| --- | --- | --- | --- |
| ALE | 67.7 ± 1.0 | 67.5 ± 0.4 | $1.92 → $2.28 (**+19%**) |
| TB4 | 56.8 ± 2.1 | 57.1 ± 3.0 | $3.12 → $3.35 (+7%) |

→ **Accuracy is statistically unchanged.** The accuracy gains and most of the cost savings come
from A1+A2; A3 only saves additional cost on long-horizon tasks.

**② Put Codex's prompt and tools back** (keeping Freehand's loop and context self-management)

| | Freehand | +Codex Prompt+Tools |
| --- | --- | --- |
| ALE | 67.5% | 63.7% (**−3.8pp**, cost +68%) |
| TB4 | 57.1% | 54.6% (**−2.5pp**, cost +53%) |

→ Prescriptive prompts and specialized tools are the primary driver of both score loss and cost
inflation.

**③ mini-swe-agent** (also bash-only, but with a fixed six-step checklist and a hardcoded 30s
timeout): trails by 3.5pp on TB4 (53.7 vs 57.1) at 35% higher cost ($4.21 vs $3.12), with nearly
double the cross-round SD (±5.5 vs ±3.0). → What this isolates is the cost of a **fixed workflow
plus a fixed timeout**, not of being bash-only.

### crutch → cage (the signature experiment)

Same benchmark (TB4), bucketed by model capability, the sign flips:

| Family | Weaker model: first-party wins | Frontier: Freehand wins |
| --- | --- | --- |
| GPT-6 | Codex **+5.7pp** (Sol 34.9 vs 29.2) | Freehand **+2.5pp** (astra 57.1 vs 54.6) |
| Claude | Claude Code **+6.7pp** (Sonnet 5.5 41.6 vs 34.9) | Freehand **+7.0pp** (Opus 61.9 vs 54.9) |
| Other | DeepSeek Harness **+5.1pp** (V4.1 Flash 28.9 vs 23.8) | Freehand **+7.6pp** vs Gemini 4 Carbon |

**The cleanest single line**: the *same* DeepSeek Harness `0.2.2rc2` that helps DeepSeek V4.1
Flash by **+5.1pp** trails Freehand by 6.0pp on GPT-6-astra and 4.4pp on Opus. → That rules out
"the other harness is just badly built" and leaves model capability as the explanation.

### Three behavioural shifts (trajectory analysis)

1. **Task-adapted programmatic execution** — on ALE, 85.1% of Freehand calls run multi-stage
   pipelines or bespoke Python scripts, against 51.5% for Codex.
2. **Polling and reminder loops disappear** — Codex averages 11.6 `write_stdin` PTY polls per
   task on ALE; Freehand averages **0**. Claude Code injects **38–199** runtime reminders per
   task, which "roughly doubl[es] model turns at matched command counts".
3. **Horizon-adaptive memory curation** — context editing rises smoothly from **0.2%** on
   AutomationBench (N=600; short tasks leave history untouched entirely) to **58.6–64.3%** on
   TB-Science and **77.8–91.7%** on OSWorld. **No prompt rule says when to prune — the model
   learned the schedule from horizon alone.**

### A few concrete cases

- **Timeouts**: on `ctr-optimization`, Freehand sets workload-matched `timeout_s`, waits 24
  minutes in a single call, and finishes in 42 calls for $2.28; mini-swe-agent's hardcoded 30s
  forces **334 polls** across 403 calls for **$70.77** (5-round means $3.92 vs $45.99, **12×**).
  Codex's early-returning terminal drives the same task to a 5-round mean of $58.68 (**15×**).
- **No vision tool**: it base64-encodes cropped screenshots into `transcript.json` as native
  image blocks. OSWorld Task 029: Freehand 25 turns / $2.00 / score 0.96, vs Codex 202 turns /
  $19.53 / **0.00**.
- **Heavy prompts cause false refusals**: native Codex refuses `zdock` (a benign protein-dimer
  docking task) **3/3 times**; a single-variable ablation that swaps in only Codex's system
  prompt (**which contains zero biosecurity clauses**) triggers **10/10 turn-1 refusals**, against
  10/10 passes for unmodified Freehand.

---

## 3. Critical assessment

### What holds up

- **The ablations are the paper's real weight.** It honestly reports that **one of its own
  contributions (context self-management) contributes nothing to accuracy** (67.7 vs 67.5,
  56.8 vs 57.1) and only contributes cost. A team selling three innovations would not write that.
- The statistics do what they should: paired permutation plus cluster bootstrap, cross-round SD,
  runtime normalization plus an independent lockstep rerun, and a formal capability×harness
  interaction test (Appendix G).
- Appendix A records compaction formulas, enabled tool counts and static-prefix tokens for eight
  harnesses — reusable public infrastructure.
- It separates verified facts from causal claims and draws a boundary between A1–A3 and A4
  (runtime execution control) and A5 (multi-agent orchestration).

### What to discount

**1. The title overstates the scope.** The paper itself says repeatedly that it pays off "when
the model can make them well", and on weaker models first-party harnesses win by 5.1–6.7pp. The
real finding is **conditional**: the net value of a preset falls monotonically with model
capability and turns negative somewhere. The paper lists "mapping where the crossover lies" as
future work — meaning **the location of that crossover is currently unknown**, and it is the one
quantity that decides whether you should adopt this design at all. For anyone still on a
Sonnet 5.5-class model, the paper's conclusion is inverted.

**2. "Fewer tools" and "hand back the right levers" are sold together, but the ablations support
the second.** Ablation ② (adding Codex's prompt and tools back) loses points, and ablation ③
(mini-swe-agent, also bash-only) loses points too. Together they say the deciding factor is
**not tool count but who holds control**. The paper writes the accurate version itself in §5.4 —
"**Returning control, not mere simplicity**" — but the abstract still says "the best harness is
the one that decides the least", when what the experiments support is "*returns control and
supplies the levers*".

**3. A self-contradiction: Freehand's own bash tool description is not minimal at all.**
`src/freehand/prompt.md` really is 200 words and zero rules. But `_tool_specs()` in
`src/freehand/runtime/agent.py` attaches a **~250-word, highly prescriptive** description to the
`description` parameter: it mandates "Never use words like 'complex' or 'risk'", "about 5–10
English words", forbids echoing the command text, and supplies few-shot examples — **and those
examples are verbatim Claude Code's Bash tool description** (`find . -name '*.tmp' -delete →
'Find and delete temporary files recursively'`, `git reset --hard origin/main → 'Discard all
local changes and match remote main'`).

Two readings: **(a)** the rules did not disappear, they moved from the system prompt into the tool
schema — and Appendix A's static-prefix audit **counts tool schemas as preset cost**. **(b)** the
examples are lifted from Claude Code and are almost certainly net-zero for a frontier model today;
their presence says the repo did not carry "give the model the fewest rules" all the way through.
It is a small hole in its own argument.

**4. The cost accounting needs the appendix.** Costs use "unified list prices" (the Harbor adapter
hardcodes $10/$1/$50 per M input/cached-input/output tokens), and the benchmark adapter **turns
off streaming and `prompt_cache_key`**. Freehand's central mechanism — editing the transcript while
keeping prompt-cache hits on the unedited prefix — is therefore partly bypassed in the benchmark
configuration. It is consistent across harnesses so it is fair, but be aware that **the real
deployment gap could be larger (if edits stay cache-friendly) or smaller (if edits frequently
trigger a partial cache rebuild)**. The paper acknowledges this trade-off itself.

**5. "Fastest" is the weakest of the three axes.** 31.7 min vs 32.0 / 33.0 / 35.1 / 36.5 — a
1–13% spread, after a custom normalization. The Appendix H.2 lockstep rerun (17–62%) is more
persuasive, but that figure is the maximum against each other harness, not a mean.

**6. The OSWorld comparison is asymmetric.** Every other harness connects to the official desktop
GUI MCP server; Freehand deliberately does not, using bash and base64-encoded screenshots instead.
The paper states this plainly, which is honest. But it means the OSWorld win partly comes from
*not* using desktop MCP tools — which is its thesis, so the comparison never answers "if bash
suffices, why does anyone need 20+ desktop tools". It answers with a case study (scripted
pyautogui batching), credible but single-run.

**7. The conclusion is self-fulfilling.** The paper's closing note says today's frontier models
are post-trained largely on first-party tool schemas, and that "training models directly with a
shell, an editable memory, and a meter may widen these gains further". That is an admission that
Freehand's win may **partly come from the training distribution** (models have seen a great many
tool calls, and very few editable transcripts of their own). Change how models are trained and the
optimal harness moves. **This is a conditional result, not an invariant.**

---

## 4. Relation to Codape

We sit on the opposite side of this paper — and the experimental data points at several things
that can be checked directly against the code (see
[section 5](#5-verifiable-comparison-checklist)).

### Three-axis comparison

| Axis | Freehand | Codape |
| --- | --- | --- |
| **A1** strategy | zero rules | system prompt + per-turn nudge / reminder injection |
| **A2** execution | one `bash`, timeouts **1–86,400s** | 44 tool modules in `crates/tools/src/builtins/`, bash timeout default 60s / **max 600s** |
| **A3** memory | `transcript.json`, editable by the model | threshold-driven compaction (`ContextWindowResolver` derives the window) |

The misalignment in one sentence: **on A3 we give feedback but no lever; on A2 we give the lever
but cap it.**

### Three findings

**① `MAX_TIMEOUT_SECS = 600` is exactly the preset the paper names.**
We already have the `self_managed_timeout` capability, so the lever exists — but the ceiling is
600 seconds, past which a foreground command moves to the background and forces a job plus
polling. The paper's trajectory analysis is precisely a bill for that polling: Codex averages 11.6
polls per task and Freehand 0; mini-swe-agent's hardcoded 30s buys 403 calls / $70.77 against
Freehand's 42 calls / $2.28. What is this ceiling protecting? Against orphaned processes, the
background-job mechanism already covers it; against a benchmark runner's timeout, that is the
runner's business and does not belong in the tool's contract.

**② We have a meter, but it is time-only and it carries instructions.**
`next_reminder()` at `crates/core/src/limits.rs:165` produces text like:

```
Time check (25 % of the budget used): 70 s of 100 s have passed, about 70 s remain.
Keep the remaining work inside the budget.
```

Freehand's meter is:

```
[harness] turn <t> | context <c> tokens | total in <i> (cached <k>) out <o> | $<d> | <m> min elapsed
```

Both differences matter. **(a)** We report **time**; Freehand reports **context size, tokens and
dollars** — and the A3 ablation shows it is the latter that drives the model to prune ("Armed with
explicit resource feedback, the model decides whether, when, and how to curate its working
memory"). **(b)** Our reminder carries urgency instructions ("stop exploring and make sure the
deliverable is on disk"), while Freehand's meter "tells the model where it stands but never what
to do about it".

**③ Two recent commits move in exactly the direction the paper criticises.**
`ee1f69e8 a headless session that never ran a test is sent back once` and
`7e1edcec when no test suite exists, the nudge demands a property checklist` — both add runtime
reminders on the A1 axis. Claude Code injects 38–199 per task, and the paper's observation is
that this "roughly doubl[es] model turns at matched command counts". **When we added a nudge, did
we measure its effect on turn count and cost?** If a nudge buys +5% pass rate for +30% turns,
it is a loss under Freehand's accounting.

### We are not in the same cell as it — and that matters

Freehand has **no sandbox and no approval prompt** (`docs/security.md`: every command runs with
your permissions and nothing asks first, relying on an external container or VM). Codape sells
"real sandboxing, audited end to end".

But the paper's Impact Statement draws the line itself:

> decisions about how to solve a task are best left to the model, while **safety boundaries such
> as permissions and sandboxing are best enforced by the execution environment** rather than by
> prompt-level rules.

In other words — **Freehand delegated the permission boundary to the host environment; we built
it into the harness. Neither is wrong; they are two product positions. But absorbing its harness
conclusions does not require dropping the sandbox, only stopping the expression of the sandbox as
prompt rules.** That sentence is actually favourable to our positioning: they concede the half
they do not solve.

### An experiment we already have the skeleton for

We already run Harbor (`docs/tb-harbor-4.1.md`, `harbor==0.27.0`, `terminal-bench@4.1.0`), and
Freehand's benchmark adapter also hangs off Harbor (`freehand.integrations.harbor:FreehandAgent`).
And `docs/benchmark.md:164`, the "Codape vs Claude Code, same model" control — same instance, same
commit, same image, same served model, same window, same wall clock — **is the same control
experiment the paper ran, and we already have the scaffolding.** Adding one more `--agent
freehand` to that runner would let us rerun the paper's signature experiment against our own
failure ledger, using our own six unresolved instances to check whose patch is right. That is
worth more than reading the paper.

---

## 5. Verifiable comparison checklist

Every item is either checkable against a file:line in this repository, or falsifiable with one
experiment.

### A. Fact checks (confirm by reading the code)

| # | Claim | Where | Note |
| --- | --- | --- | --- |
| A1 | bash default timeout is 60s | `crates/tools/src/builtins/bash_tool.rs:45` | `DEFAULT_TIMEOUT_SECS` |
| A2 | bash timeout ceiling is **600s** | `crates/tools/src/builtins/bash_tool.rs:48` | `MAX_TIMEOUT_SECS`; Freehand allows 86,400 |
| A3 | A foreground command past its timeout is **not killed** — it moves to the background | `bash_tool.rs:380–384` | that is what forces a job plus polling |
| A4 | The `self_managed_timeout` capability exists and the executor honours it | `crates/tools/src/tool.rs:329`, `crates/tools/src/executor.rs:177` | the lever is built; the ceiling is the gap |
| A5 | Tools that already declare it | `bash_tool.rs:410`, `powershell_tool.rs:65`, `agent_tool.rs:173`, `job_tools.rs:356`, `mcp_auth_tool.rs:87`, `ask_user_question_tool.rs:66` | coverage is already broad |
| A6 | The model-facing meter is **time-only** and carries urgency instructions | `crates/core/src/limits.rs:165–180` (produced), `crates/core/src/engine/mod.rs:2673` (injected) | no per-turn context / tokens / cost |
| A7 | A second reminder: missing-deliverable reminders at the 50% and 90% marks | `crates/core/src/engine/mod.rs:719` (`reminder()`) | second injection point on the A1 axis |
| A8 | A3 is threshold compaction; the model has no editing lever | `docs/compact.md`, `crates/core/src/types.rs:1086` (`ContextWindowResolver`) | there is no `transcript.json` equivalent |
| A9 | Size of the tool surface | `crates/tools/src/builtins/*.rs` (44 files) + `chrome/` | Freehand has 1; Pi, the smallest competitor, has 4 |

### B. Hypotheses worth falsifying (need an experiment)

| # | Hypothesis | Experiment | Measure |
| --- | --- | --- | --- |
| B1 | The 600s ceiling manufactures polling cost on long tasks | Raise `MAX_TIMEOUT_SECS` to 86,400 and run before/after on long-compute tasks (`ctr-optimization`-class) | calls/task, cost/task, wall clock |
| B2 | A nudge's benefit is smaller than its turn cost | A/B the nudges from `ee1f69e8` / `7e1edcec`, off vs on | Δpass rate vs Δturns vs Δcost |
| B3 | A per-turn cost + context meter buys cheaper context management | Add a model-facing footer line (context size / tokens / cost, no instructions) | cumulative input tokens, $/task (against the A3 ablation) |
| B4 | Swapping the harness changes our failure attribution | Add `--agent freehand` to the runner and run `docs/benchmark.md`'s six unresolved instances | the two-patch table, same reading |
| B5 | Our sandbox conclusion survives their framework | Read the Impact Statement's division of responsibility and check whether our harness expresses safety as prompt rules | any safety constraint in rule form |

### C. Design principles worth adopting

1. **Deleting a preset is not enough; hand back the lever with it.** For every decision we make
   on the model's behalf, ask: can the model make a better call using in-task evidence? And if we
   hand it over, does it hold the lever — a parameter that sets the capability, plus a meter that
   shows it the current state?
2. **Keep the evaluator and permission control outside the evolution loop.** This is AHE's
   read-only boundary from the Weng survey: verifier, runs, tracer and model config read-only, so
   gains stay attributable.
3. **A meter reports state and nothing else.** The moment a meter contains "you should…", it has
   degenerated into a preset.

---

## 6. Conclusion

**If you take one thing**: the trustworthy core is not "the minimal harness wins" but
"**handing a decision back to the model only works if you hand back the lever with it**".
Freehand's answers are `timeout_s` for timeouts, and `transcript.json` plus that footer line for
memory.

By that ruler, our cheapest next step is not deleting tools but **changing the meter from
"time plus instructions" to "context + tokens + cost, no instructions"** — it presupposes nothing
and blocks no decision, but it is the precondition for "let the model manage its own context".
Without it, that sentence is empty.

**How to read the paper**: as conditional evidence, not a universal conclusion. The ablations and
the signature experiment are credible; the title, abstract and README first screen claim more
than the experiments support — the crossover's location is unknown, and the paper itself concedes
the conclusion may move with the training distribution.

---

## Appendix: files and figures

| Item | Value |
| --- | --- |
| Paper | arXiv:2612.02442, 2026-12-01 |
| System prompt | `src/freehand/prompt.md`, 1152 bytes, ~200 words, zero rules |
| bash tool schema | `src/freehand/runtime/agent.py`, `_tool_specs()`, `bash(command, timeout_s?)`, 1–86,400s |
| Editable context | `transcript.json`, provider-native message format, rewritten every turn |
| Footer format | `[harness] turn <t> \| context <c> tokens \| total in <i> (cached <k>) out <o> \| $<d> \| <m> min elapsed` |
| Session directory | `$FREEHAND_SESSION` (default `/freehand`); the call trace lives **outside** that tree, where the model does not look |
| Default timeout | 120s (Freehand) vs 60s (Codape) |
| Harnesses audited | Codex / Gemini CLI / Claude Code / DeepSeek Harness / OpenCode / Pi / Copilot CLI / Aider + mini-swe-agent |
| Benchmarks | TB4 (63 tasks), TB-Science (70), ALE (105), OSWorld 2.1 (108), AutomationBench (600) |
| Reproduction entry point | `freehand.integrations.harbor:FreehandAgent` (Harbor, Python 3.12+) |
