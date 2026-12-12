//! The headless run: `run_headless` and its supporting cast — the
//! verification pass that re-reads a deliverable with fresh eyes, the
//! working-tree diff it reviews, the event drain that turns engine events
//! into output text, and the final-output shaping a caller prints.
//! Split out of the REPL monolith (6.5).

use anyhow::Result;
// Brings `write!` into scope for the checkpoint nudge below; unused as a method here.
use std::fmt::Write as _;

use codape_core::engine::TerminalReason;
use codape_core::types::{Message, MessageContent};

use super::ReplLoop;
// ── exit watchdog ────────────────────────────────────────────────────────
//
// The campaign caught this class twice in one day, both on binaries that
// already bounded the teardown joins they knew about: a headless run wrote
// its `result` frame in full (`success`, 237 turns on `legacy-utility-triage`;
// `error_during_execution` on `retro-console-soc`), and the process then
// simply never returned — parked inside `main`'s future with every runtime
// thread idle, and in the second case *ignoring SIGTERM* as well. Once the
// answer is on the stream, nothing the runtime is still doing has a claim on
// the process; the harness's wall clock is what pays for every minute of it.
//
// The watchdog is a plain thread, not a task: the failure it guards is a
// wedged runtime, and a task would die with it. It re-arms on every emitted
// `result` frame (the last one wins) and stands down the moment the run
// genuinely finishes.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long the process may take, after the last headless `result` frame,
/// to exit on its own merits. Teardown that needs longer is the bug this
/// exists for; the incidents had not exited after thirty *minutes*.
pub const EXIT_WATCHDOG_GRACE: Duration = Duration::from_secs(30);

static RESULT_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
static EXIT_APPROVED: AtomicBool = AtomicBool::new(false);
static WATCHDOG_ARMED: std::sync::Once = std::sync::Once::new();

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// The watchdog's whole decision, pure so it is testable without being
/// allowed to kill the test runner.
#[must_use]
pub const fn watchdog_should_fire(deadline_ms: u64, approved: bool, now_ms: u64) -> bool {
    deadline_ms != 0 && !approved && now_ms >= deadline_ms
}

/// Arm (once) and re-deadline the watchdog after a headless `result` frame.
pub fn arm_exit_watchdog(grace: Duration) {
    let millis = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
    RESULT_DEADLINE_MS.store(wall_ms().saturating_add(millis), Ordering::SeqCst);
    WATCHDOG_ARMED.call_once(|| {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(Duration::from_secs(1));
                if EXIT_APPROVED.load(Ordering::SeqCst) {
                    break;
                }
                if watchdog_should_fire(RESULT_DEADLINE_MS.load(Ordering::SeqCst), false, wall_ms())
                {
                    eprintln!(
                        "[codape] exit watchdog: a result frame was written but the process \
                     did not exit within its grace; forcing exit"
                    );
                    std::process::exit(0);
                }
            }
        });
    });
}

/// Stand the watchdog down: the run finished and the process is on its way
/// out by itself.
pub fn approve_process_exit() {
    EXIT_APPROVED.store(true, Ordering::SeqCst);
}

impl super::ReplLoop {
    /// Run one prompt with no UI: the answer (or protocol stream) on stdout,
    /// Run a single query in non-interactive (headless) mode.
    ///
    /// A headless session can publish artifacts just like an interactive one,
    /// so the local origin is started before the turn and shut down after it.
    /// A failure to serve is logged by [`Self::start_artifact_serving`] and
    /// does not stop the turn.
    pub async fn run_headless(&mut self, prompt: &str) -> Result<String> {
        if let Some(error) = self.host.setup_error.as_deref() {
            return Err(anyhow::anyhow!("{error}"));
        }

        self.start_artifact_serving().await;
        // Headless starts used to leave a previous session's stale "running"
        // records alone. Settle them and report on stderr: stdout carries the
        // answer (or the protocol stream) and must not gain a banner.
        for notification in self.host.background_job_notifications() {
            tracing::info!("{notification}");
            eprintln!("{notification}");
        }
        if let Some(monitors) = self.host.plugins.monitors.clone() {
            match codape_session::plugin_monitors::PluginMonitorSupervisor::start(
                &monitors,
                std::path::Path::new(&self.host.cwd),
            ) {
                Ok(supervisor) => self.host.plugins.supervisor = Some(supervisor),
                Err(error) => tracing::warn!(%error, "plugin monitors were not started"),
            }
        }
        let mut result = self.run_headless_turn(prompt).await;
        result = self.checkpoint_required_artifacts(result, prompt).await;
        result = self.continue_until_artifacts(result, prompt).await;
        result = self.continue_after_stall(result, prompt).await;
        result = self.continue_without_tests(result, prompt).await;

        // Mod submissions become ordinary turns after the person's turn. The
        // same loop guard as the interactive path applies: submit what was
        // queued, up to three consecutive auto-turns and eight messages, then
        // stop. `plan_mod_drain` also reports a drop instead of draining a
        // backlog forever.
        if let Ok(first) = &result {
            let mut output = first.clone();
            let mut failure = None;
            let mut pending: std::collections::VecDeque<String> =
                self.host.mods.submit_queue.take().into();
            let mut auto_turns = 0usize;
            let mut submitted = 0usize;
            loop {
                pending.extend(self.host.mods.submit_queue.take());
                let mut submissions = Vec::new();
                for action in plan_mod_drain(&mut pending, auto_turns, submitted) {
                    match action {
                        ModDrainAction::Submit(text) => submissions.push(text),
                        ModDrainAction::Notice(text) => {
                            tracing::warn!("{text}");
                            eprintln!("{text}");
                        }
                    }
                }
                let Some(next) = submissions.first().cloned() else {
                    break;
                };
                for extra in submissions.into_iter().skip(1).rev() {
                    pending.push_front(extra);
                }
                auto_turns += 1;
                submitted += 1;
                let marker = format!(
                    "[mod] Auto-submitted turn {auto_turns}/{MAX_AUTO_MOD_TURNS} \
                     from a queued message"
                );
                tracing::info!("{marker}");
                eprintln!("{marker}");
                match self.run_headless_turn(&next).await {
                    Ok(more) => {
                        if !more.is_empty() {
                            if !output.is_empty() && !output.ends_with('\n') {
                                output.push('\n');
                            }
                            output.push_str(&more);
                        }
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            result = failure.map_or(Ok(output), Err);
        }

        // `--verify-on-finish`: after the task's own turn, read the working
        // tree back against the task and repair once if the review finds a
        // problem. A run that already failed stays failed: there is nothing
        // to review, and its error is the result.
        if self.host.options.verify_on_finish && result.is_ok() {
            let answer = result.unwrap_or_default();
            match self.run_verification_pass(prompt).await {
                Ok(report) => result = Ok(join_verification_report(&answer, &report)),
                // The review is advisory. Losing the delivered answer because
                // the review turn hit an API error would be worse than
                // reporting the answer without a review.
                Err(error) => {
                    tracing::warn!(%error, "verification pass did not finish");
                    eprintln!("verification pass did not finish: {error}");
                    result = Ok(answer);
                }
            }
        }

        // The session is over: this is the only hook that runs after the last
        // turn, so a session record is written here rather than from the
        // command that happened to end it. The engine latches, so the
        // interactive exit path and an interrupt cannot fire it a second time.
        if let Some(engine) = self.host.session.engine.as_ref() {
            let reason = if result.is_ok() { "completed" } else { "error" };
            engine.fire_session_end_hook(reason).await;
        }

        // Headless runs used to leave no transcript behind, so `--print`
        // sessions could not be resumed or found by `/resume`. Persist what
        // the turn produced; slash-command-only runs are covered too.
        self.host.persist_headless_session();
        if let Some(mut supervisor) = self.host.plugins.supervisor.take() {
            supervisor.stop().await;
        }
        self.stop_artifact_serving().await;
        result
    }

    /// Run the `--verify-on-finish` review, repairing once if it fails.
    ///
    /// The review is an ordinary turn in the same session, so it has the
    /// conversation and the tools: it can run the covering test instead of
    /// reasoning about it. It asks the questions a run that changed a public
    /// call convention and then rewrote the failing specs never asked: which
    /// test covers the behavior, is it green, did the call convention change,
    /// and were tests edited to agree with the code.
    pub async fn run_verification_pass(&mut self, task: &str) -> Result<String> {
        use std::fmt::Write as _;

        const REPAIR_REPORT_LIMIT: usize = 8 * 1024;

        let diff = self.working_tree_diff();
        let prompt = verification_prompt(task, &diff);
        let report = self.run_headless_turn(&prompt).await?;
        if !verification_failed(&report, &diff) {
            return Ok(report);
        }
        // One repair turn, then a second review. A run that needed the repair
        // should not report the verdict it just fixed, and a run that ignored
        // the report keeps the second verdict in its text.
        let repair = format!(
            "The verification pass found a problem with the working tree:\n\n{}\n\n\
             Fix the cause in the code, not in the test: restore any test the diff changed \
             to fit the code, keep the existing call convention unless every caller agrees \
             on the new one, and restore any observable property the diff dropped unless the \
             task explicitly asks for it to change. Run the covering test again. If the review \
             reported `COVERAGE: NONE`, add the smallest test that pins the behavior the task \
             asks for: derive its expected values from the task and from what the code did \
             before the change, run it, and fix the code if it fails. State what you changed.",
            truncate_on_char_boundary(report.trim(), REPAIR_REPORT_LIMIT),
        );
        let mut text = report;
        match self.run_headless_turn(&repair).await {
            Ok(note) => {
                text.push_str("\n\nRepair turn:\n");
                text.push_str(note.trim());
            }
            Err(error) => {
                let _ = write!(text, "\n\n(repair turn did not finish: {error})");
                return Ok(text);
            }
        }
        let prompt = verification_prompt(task, &self.working_tree_diff());
        match self.run_headless_turn(&prompt).await {
            Ok(second) => {
                text.push_str("\n\nSecond review:\n");
                text.push_str(second.trim());
            }
            Err(error) => {
                let _ = write!(text, "\n\n(second review did not finish: {error})");
            }
        }
        Ok(text)
    }

    /// A bounded view of the working tree for the review.
    ///
    /// Untracked paths are listed rather than diffed, because `git diff` does
    /// not show them and a new file is exactly the change a review must see.
    pub fn working_tree_diff(&self) -> String {
        const LIMIT: usize = 48 * 1024;
        // The hardened command: the review runs `git` on a checkout the
        // session may not have created, and the hardening table is what
        // keeps a repo-set `core.fsmonitor` or `diff.external` from running
        // a program of the checkout's choosing with the user's authority.
        // `--no-ext-diff --no-textconv` stops the `.gitattributes` route
        // (`diff.<driver>.textconv` can point anywhere); `-c
        // safe.directory=<cwd>` keeps the container-checkout read working
        // without the wildcard's blanket waiver.
        let safe = format!("safe.directory={}", self.host.cwd);
        let runs: [(&str, Vec<&str>); 3] = [
            (
                "git status --porcelain",
                vec!["-c", &safe, "--no-optional-locks", "status", "--porcelain"],
            ),
            (
                "git diff --stat",
                vec![
                    "-c",
                    &safe,
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--stat",
                ],
            ),
            (
                "git diff",
                vec!["-c", &safe, "diff", "--no-ext-diff", "--no-textconv"],
            ),
        ];
        let mut out = String::new();
        for (label, args) in runs {
            let output = match codape_core::git_hardening::git_command()
                .args(&args)
                .current_dir(&self.host.cwd)
                .output()
            {
                Ok(output) => output,
                Err(error) => return format!("(git could not be run: {error})"),
            };
            if !output.status.success() {
                continue;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            let text = text.trim_end();
            if text.is_empty() {
                continue;
            }
            out.push_str("### ");
            out.push_str(label);
            out.push('\n');
            out.push_str(text);
            out.push_str("\n\n");
        }
        if out.is_empty() {
            return "(no diff was available: the working tree has no changes, or this is \
                    not a git repository)"
                .to_string();
        }
        if out.len() > LIMIT {
            let end = truncate_on_char_boundary(&out, LIMIT).len();
            out.truncate(end);
            out.push_str("\n(diff truncated)\n");
        }
        out
    }

    /// Whether the session's transcript shows enough tool calls to be real
    /// work rather than a question.
    fn session_did_real_work(&self) -> bool {
        match self.host.session.engine.as_ref() {
            Some(engine) => session_tool_call_count(&engine.session().messages) >= 3,
            None => false,
        }
    }

    /// After the first turn, ask for a baseline delivery when the deliverable
    /// is still missing.
    ///
    /// The end-of-run artifact continuation comes too late for the failure
    /// that earned it: `rs-archive-clone` spent three hours and 368 turns
    /// reverse-engineering a codec, never once wrote `/app/archive-clone`,
    /// and died in a context-bloated stall — every rescue nudge after that
    /// point met a session too big to answer in turn. The checkpoint fires
    /// while the session is young and can still act: write a first working
    /// version now, keep it current in later turns. Once, and only when the
    /// first turn did real tool work — a research turn with nothing produced
    /// yet has nothing to deliver.
    pub async fn checkpoint_required_artifacts(
        &mut self,
        result: Result<String>,
        prompt: &str,
    ) -> Result<String> {
        if prompt.starts_with('/') {
            return result;
        }
        let Ok(_) = &result else {
            return result;
        };
        let (missing, hedged) = self.unfinished_required_artifacts();
        if missing.is_empty() && hedged.is_empty() {
            return result;
        }
        if !self.session_did_real_work() {
            return result;
        }
        tracing::info!(
            missing = ?missing,
            hedged = ?hedged,
            "deliverable checkpoint: first turn ended with required artifacts unfinished"
        );
        let mut nudge = format!(
            "Checkpoint: the request's deliverable is still missing: {}. Write a first working \
             version to those paths now — a partial but correct deliverable is worth points, an \
             empty path is worth zero. Keep the same paths current from here on: update the \
             files as the work improves, and never leave them empty at the end.",
            missing.join("; ")
        );
        if !hedged.is_empty() {
            if !missing.is_empty() {
                nudge.push_str(" Also: ");
            }
            // `write!` into the same buffer rather than `push_str(&format!(..))`.
            let _ = write!(
                nudge,
                "these deliverables already hedge in a field — {} — and a field left as \
                 `unknown` or `not-applicable` scores as no answer at all. Derive the real value \
                 from the data on disk and rewrite the file with it.",
                hedged.join("; ")
            );
        }
        self.run_headless_turn(&nudge).await
    }

    /// Send a finished headless run back to work when its deliverable is
    /// missing.
    ///
    /// A headless run has nobody to look at the result. The model can spend
    /// the whole budget building the right pipeline and stop one step short of
    /// writing the file — a search that leaves only scratch files scores the
    /// same as no work at all. The check is only as good as the paths it was
    /// given (`--require-artifact`, or the paths the request names), and the
    /// continuation is capped: a model that will not produce the artifact in
    /// three tries will not produce it in ten.
    ///
    /// A turn that ended in an error gets one rescue as well, when the session
    /// behind it did real work: the error is already on the wire as a frame,
    /// but the graded artifact still beats the error message. The rescue
    /// result replaces the error only if the rescue itself finished.
    pub async fn continue_until_artifacts(
        &mut self,
        mut result: Result<String>,
        prompt: &str,
    ) -> Result<String> {
        /// How many times a finished run is sent back for a missing artifact.
        const MAX_ARTIFACT_CONTINUATIONS: usize = 3;
        /// How many times it is sent back to fill in a hedged field. Smaller than the
        /// missing-artifact budget on purpose: a deliverable is already on disk, and a
        /// model that wrote `not-applicable` once often will not derive it on a second
        /// ask either — every round past that is cost without a change in answer.
        const MAX_HEDGE_CONTINUATIONS: usize = 2;

        if prompt.starts_with('/') {
            return result;
        }
        let mut continuations = 0;
        let mut hedge_rounds = 0;
        let mut error_rescued = false;
        loop {
            let (missing, hedged) = self.unfinished_required_artifacts();
            if missing.is_empty() && hedged.is_empty() {
                return result;
            }
            if result.is_err() {
                if error_rescued {
                    return result;
                }
                if !self.session_did_real_work() {
                    return result;
                }
                error_rescued = true;
            } else if !missing.is_empty() {
                if continuations >= MAX_ARTIFACT_CONTINUATIONS {
                    return result;
                }
                continuations += 1;
            } else {
                if hedge_rounds >= MAX_HEDGE_CONTINUATIONS {
                    return result;
                }
                hedge_rounds += 1;
            }
            let reminder = unfinished_artifact_reminder(&missing, &hedged);
            tracing::info!(
                missing = ?missing,
                hedged = ?hedged,
                attempt = continuations,
                hedge_attempt = hedge_rounds,
                "headless turn ended with the required artifact unfinished"
            );
            eprintln!("{reminder}");
            result = self.run_headless_turn(&reminder).await;
        }
    }

    /// Send a run that stalled with no output back once.
    ///
    /// A turn that ends having produced nothing — the model spent its ceiling
    /// thinking and the larger-ceiling re-ask bought nothing either — is not a
    /// finished task, and a run that did productive work before the stall
    /// loses all of it. The artifact continuation covers a missing
    /// deliverable; this covers a missing turn: one re-submission that asks
    /// the model to act with tools, after which whatever happens is what gets
    /// reported.
    pub async fn continue_after_stall(
        &mut self,
        result: Result<String>,
        prompt: &str,
    ) -> Result<String> {
        if prompt.starts_with('/') {
            return result;
        }
        if !Self::terminal_is_a_stall(self.host.last_terminal.as_ref()) {
            self.host.last_terminal = None;
            return result;
        }
        self.host.last_terminal = None;
        tracing::info!(
            "headless turn ended with no output after a productive run; re-submitting once"
        );
        let nudge = "Your previous turn ended without acting: no tool ran and nothing was \
             written. Continue the task from where you left off and act with tools now.";
        self.run_headless_turn(nudge).await
    }

    /// Whether a turn's terminal says it stalled: the model spent the output
    /// ceiling thinking and produced nothing, even after the request layer's
    /// larger-ceiling re-ask.
    pub(crate) const fn terminal_is_a_stall(reason: Option<&TerminalReason>) -> bool {
        matches!(
            reason,
            Some(TerminalReason::TokenLimitStop { produced: false })
        )
    }

    /// Send a run that did real work but never ran a test back once.
    ///
    /// Three benchmark runs delivered code the graded tests then failed — a
    /// `remove_node` that left an incident edge behind, an anonymization
    /// token that collided between two entities — and in each one the model
    /// had spent a whole session verifying its work with *self-built*
    /// scripts while the task's own test suite sat unrun in the container.
    /// The prompt's self-verification rule does not move this model to run
    /// graded tests (three runs, zero test-like calls between them), so the
    /// harness says it once: a session with real tool work behind it and no
    /// test-like command anywhere in its transcript gets one re-submission
    /// that asks for the suite. Whatever happens after that is reported.
    ///
    /// Opt-in, not default: an ordinary one-shot headless run should not grow
    /// a turn, and a session recorded by the cassette harness cannot grow one
    /// either (the replay would ask for a recording that does not exist). The
    /// benchmark adapter sets `CODAPE_HEADLESS_TEST_NUDGE=1` for its runs.
    pub async fn continue_without_tests(
        &mut self,
        result: Result<String>,
        prompt: &str,
    ) -> Result<String> {
        if prompt.starts_with('/') {
            return result;
        }
        if !test_nudge_enabled() {
            return result;
        }
        let Ok(_) = &result else {
            return result;
        };
        let needs_nudge = match self.host.session.engine.as_ref() {
            Some(engine) => session_needs_test_nudge(&engine.session().messages),
            None => false,
        };
        if !needs_nudge {
            return result;
        }
        tracing::info!("headless session ended with tool work but no test run; re-submitting once");
        let nudge = "This session did real work with tools but never ran a test suite. \
             Before finishing: locate the task's own tests (a tests/ directory, a \
             test_*.py, a Makefile or package.json target, a runner config) and run \
             them the way the repository runs them. Fix any failure the run points at \
             in the code — never by editing the test. If no test suite exists, do not \
             fall back to a spot check: derive a property checklist from the task's \
             own statement — every stated requirement becomes one assertion (row \
             counts, uniqueness, cross-file consistency, formats, invariants the \
             wording implies) — write each assertion as code, and run it against the \
             deliverable now. Say in one line why no suite was run.";
        self.run_headless_turn(nudge).await
    }

    pub async fn run_headless_turn(&mut self, prompt: &str) -> Result<String> {
        if prompt.starts_with('/') {
            // Slash commands go through the same dispatch the interactive
            // non-TUI path uses. That dispatch owns the built-ins which change
            // the session — `/clear` clears, `/compact` compacts, `/model`
            // switches — and keeping a second, shorter copy of that list here
            // is how headless came to report commands it never actually ran.
            let mut buffer: Vec<u8> = Vec::new();
            self.execute_command(prompt, &mut buffer).await?;
            // A prompt command (a Markdown file in `.codape/commands/`) is a
            // template for a turn. Running it and stopping would print the
            // expansion and never ask the model, which is the one thing the
            // file exists to do.
            if let Some(expanded) = self.host.session.effects.pending_submit_prompt.take() {
                if self.host.session.engine.is_none() {
                    return Err(anyhow::anyhow!(
                        "No QueryEngine configured. Set ANTHROPIC_API_KEY or run `codape --api-key <key>`"
                    ));
                }
                let answer = self.submit_prompt(&expanded, true).await;
                let head = String::from_utf8_lossy(&buffer);
                return Ok(if head.trim().is_empty() {
                    answer
                } else {
                    format!("{head}{answer}")
                });
            }
            return Ok(String::from_utf8_lossy(&buffer).into_owned());
        }

        if self.host.session.engine.is_none() {
            return Err(anyhow::anyhow!(
                "No QueryEngine configured. Set ANTHROPIC_API_KEY or run `codape --api-key <key>`"
            ));
        }

        // A headless run has no event loop to drain the shared watcher, so it
        // starts one for exactly this turn and stops it before returning.
        // `SessionStart` is fired first: its `watchPaths` have to be known
        // before the watcher starts, and the turn's own lazy call then no-ops.
        #[cfg(feature = "hot-reload")]
        let watcher = self.host.spawn_headless_file_watcher().await;

        // Route to the QueryEngine rather than a placeholder.
        let output = self.submit_prompt(prompt, true).await;

        #[cfg(feature = "hot-reload")]
        if let Some(watcher) = watcher {
            watcher.stop().await;
        }

        Ok(output)
    }

    /// Drain pending events from the event channel, appending text deltas to
    /// the output.
    /// Drain events that arrived before the turn, framing them for a host.
    ///
    /// A mod's `SessionStart` UI is emitted before `submit_prompt` reaches its
    /// turn loop; draining it without the sink would silently drop the
    /// `mod_ui` frame while still appending the rendered block to the answer.
    pub fn drain_events_with_sink(
        &mut self,
        output: &mut String,
        protocol: &mut Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>>,
        session_id: &str,
    ) {
        let mut mod_ui = Vec::new();
        self.host
            .drain_events_inner(output, protocol.as_mut(), session_id, &mut mod_ui);
        if !mod_ui.is_empty() {
            append_mod_ui_block(output, &mod_ui);
        }
    }

    #[cfg(test)]
    pub fn drain_events(&mut self, output: &mut String) {
        let mut mod_ui = Vec::new();
        self.host.drain_events_inner(output, None, "", &mut mod_ui);
        if !mod_ui.is_empty() {
            append_mod_ui_block(output, &mod_ui);
        }
    }
}

/// Attach a session's accumulated usage to a closing `result` frame.
///
/// The frame's shape is upstream of this crate ([`ResultFrame::data`] is
/// flattened), so nothing needed to change to add it — which is why its
/// absence went unnoticed for so long: hosts were reading a field that no
/// producer wrote. `total_cost_usd` is omitted rather than guessed when a
/// model has no known price; see [`CostTracker::known_total_cost`].
///
/// [`CostTracker::known_total_cost`]: codape_core::cost::CostTracker::known_total_cost
pub fn attach_usage_to_frame(
    frame: &mut codape_events::ResultFrame,
    tracker: &codape_core::cost::SharedCostTracker,
) {
    frame
        .data
        .insert("usage".to_string(), usage_json(&tracker.session_usage()));
    if let Some(cost) = tracker.known_total_cost() {
        frame
            .data
            .insert("total_cost_usd".to_string(), serde_json::json!(cost));
    }
}

/// Attach this submit's provider and tool time to a closing `result` frame.
///
/// `duration_ms` on the frame already says how long the submit took; it says
/// nothing about where the time went. Two numbers that add up to no more than
/// it do, and they are the difference between "the model is slow" and "the
/// tools are slow" — the question a benchmark asks when one harness finishes a
/// task in half the wall clock.
///
/// Only these two. `duration_ms` also covers context building, hooks,
/// compaction and the gap between turns, so subtracting them leaves an
/// "everything else" figure that is not an attributable cost.
pub fn attach_timing_to_frame(
    frame: &mut codape_events::ResultFrame,
    tracker: &codape_core::cost::SharedCostTracker,
    turns_before: u32,
) {
    // `timing` sums the completed turns' history *and* the turn in progress.
    // The progress half matters here and nowhere else: this frame is written
    // for a turn that never reached `end_turn`, so summing history alone
    // reported `model_ms: 0` / `tool_ms: 0` for a run that had been going for
    // half an hour.
    let (model_ms, tool_ms) = tracker.timing(turns_before);
    frame
        .data
        .insert("model_ms".to_string(), serde_json::json!(model_ms));
    frame
        .data
        .insert("tool_ms".to_string(), serde_json::json!(tool_ms));
}

/// The `usage` object a `result` frame carries.
///
/// Field names follow the reference: `input_tokens` and `output_tokens` are
/// what the provider billed, and the two cache fields mean what they mean
/// there — Anthropic reports only the uncached portion as `input_tokens`, so
/// the four together are the request. A consumer that wants one number wants
/// [`UsageSummary::prompt_tokens`](codape_core::types::UsageSummary::prompt_tokens)
/// plus the output count, which is what `format_summary` prints.
///
/// Both spellings of the cache keys go out. The reference uses the long form;
/// this repository's own consumers (`bridge_launcher`, the SWE-bench runner)
/// accept either, and a host written against one of them should not have to
/// break because the other was chosen here.
pub fn usage_json(usage: &codape_core::types::UsageSummary) -> serde_json::Value {
    serde_json::json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cache_read_input_tokens": usage.cache_read_tokens,
        "cache_creation_input_tokens": usage.cache_creation_tokens,
        "cache_read_tokens": usage.cache_read_tokens,
        "cache_creation_tokens": usage.cache_creation_tokens,
    })
}

/// Build the one closing `result` for a turn that never reached its normal exit.
///
/// Two paths write such a frame: a signal that stops the turn mid-flight, and
/// a turn task that ended without handing its engine back. Both are the one
/// place the run's spend can still be reported, and both used to report none
/// of it — along with a hardcoded `num_turns: 1`. Building the frame here
/// keeps the two from drifting: the second path was fixed only because it
/// differed from the first, and a third copy would differ again.
///
/// The turn count is passed as the counter and its starting value rather than
/// as a finished number, so that no call site *can* supply a literal. The
/// hardcoded `1` was not a slip at one site — it was a shape that invited one,
/// and the same frame was written twice with the same wrong number.
#[allow(clippy::too_many_arguments)]
pub fn unfinished_result_frame(
    session_id: &str,
    subtype: &str,
    elapsed: std::time::Duration,
    turn_counter: &codape_core::engine::TurnCounter,
    turns_before: u32,
    cost_tracker: Option<&codape_core::cost::SharedCostTracker>,
    message: &str,
) -> codape_events::ResultFrame {
    let mut frame = codape_events::ResultFrame::error(
        session_id.to_string(),
        subtype,
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        turn_counter.consumed_since(turns_before),
    );
    frame.data.insert(
        "error".to_string(),
        serde_json::Value::String(message.to_string()),
    );
    // The turn in progress has no history entry, so `timing_since` alone
    // reports zero for a run that had been going for half an hour.
    if let Some(tracker) = cost_tracker {
        attach_usage_to_frame(&mut frame, tracker);
        attach_timing_to_frame(&mut frame, tracker, turns_before);
    }
    frame
}

/// Write the one closing `result` for a turn a signal cut short.
///
/// The turn never reaches its normal exit, so nothing else will write this
/// frame; leaving it unwritten is what makes a timed-out run look like a crash
/// to whoever reads the stream. `interrupted` is its own subtype rather than
/// `error_during_execution` because nothing failed — the run was stopped from
/// outside, and its container state is a partial answer.
pub fn write_interrupted_result(
    protocol: &mut Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>>,
    session_id: &str,
    elapsed: std::time::Duration,
    turn_counter: &codape_core::engine::TurnCounter,
    turns_before: u32,
    cost_tracker: Option<&codape_core::cost::SharedCostTracker>,
    message: &str,
) {
    let Some(sink) = protocol.as_mut() else {
        return;
    };
    let turn = sink.begin_turn(session_id.to_string());
    let frame = unfinished_result_frame(
        session_id,
        codape_events::protocol::result_subtype::INTERRUPTED,
        elapsed,
        turn_counter,
        turns_before,
        cost_tracker,
        message,
    );
    if let Err(error) = turn.emit_turn_complete(frame) {
        tracing::warn!("could not write the interrupted result: {error}");
    }
}

/// Append a rendered mod UI block to a headless turn's output.
///
/// Headless runs have no transcript pane; the block joins the turn's output
/// rather than being printed live from the event loop. A blank line separates
/// it from model text when the preceding output did not end with one.
pub fn append_mod_ui_block(output: &mut String, elements: &[codape_core::ui_protocol::UiElement]) {
    let rendered = codape_ui::mod_elements::render_mod_ui_text(
        elements,
        codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
    );
    if rendered.is_empty() {
        return;
    }
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str(&rendered);
    output.push('\n');
}

/// The review turn's instruction for `--verify-on-finish`.
///
/// The questions are the ones whose answers separated the two harnesses on
/// the same failing tasks: a run that could name the covering test and see it
/// green, and that would not change a call convention, reached the accepted
/// fix; a run that omitted them rewrote the specs instead.
pub fn verification_prompt(task: &str, diff: &str) -> String {
    format!(
        "Verification pass. The task below was just worked on in this session, and the \
         working tree holds the result. Review it before it is reported. Use the tools: read \
         the diff, locate the test that covers the changed behavior, and run it unfiltered.\n\n\
         Answer each question on its own line, starting with its number:\n\
         1. Which test file and test name cover the behavior the task asked to change? If none \
         does, say so.\n\
         2. Is that test green in the working tree, run the way the repository runs it? Quote \
         the summary line.\n\
         3. Did the change alter how an existing function or method is called — its arity, \
         argument types, or what an argument means? If it did, do all callers and tests still \
         use the original convention?\n\
         4. Does the diff modify or delete a test to make it match the new code? If so, that \
         is a failure: restore the test's own assertions.\n\
         5. For the input in the task and the edge cases next to it, list the observable \
         properties of the output before and after the change (base, sign and prefix, case, \
         digit separators, width and padding, ordering). The task authorizes changing only the \
         property it complains about; does the diff change or drop any other property? If the \
         changed path is gated by a flag, locale, mode, encoding, or format spec, exercise at \
         least one non-default value with the feature on: the default may be a no-op.\n\n\
         Then give the test that covers the behavior on its own line, exactly one of:\n\
         `COVERAGE: <test file>::<test name>` or `COVERAGE: NONE`.\n\
         Write `COVERAGE: NONE (no test harness)` only when the repository has no test harness.\n\n\
         If any answer shows a problem, fix the code now — not the test — and say what you \
         changed. A passing verdict with `COVERAGE: NONE` is valid only when the diff changes no \
         code. Do not add documentation or unrelated polish. End with exactly one line: \
         `VERIFICATION: PASS` or `VERIFICATION: FAIL: <reason>`.\n\n\
         Task:\n{task}\n\nWorking tree:\n{diff}"
    )
}

/// Whether a review reported a problem or failed to establish coverage.
///
/// The review already knows when no test covers the changed behavior; before
/// this gate it could say so and still end with `VERIFICATION: PASS`, because
/// the verdict was the only thing read. A code diff with `COVERAGE: NONE` (or
/// no coverage line at all) is not a verified fix, so it gets the same repair
/// turn as an explicit failure. Test-only and documentation-only diffs are
/// exempt: there is no code behavior for a test to cover.
pub fn verification_failed(report: &str, diff: &str) -> bool {
    report.contains("VERIFICATION: FAIL")
        || (coverage_is_unproven(report) && diff_touches_code(diff))
}

/// Whether the report leaves the covering test unnamed or says there is none.
///
/// `COVERAGE: NONE (no test harness)` is the explicit exemption for
/// repositories with no tests to run.
pub fn coverage_is_unproven(report: &str) -> bool {
    let line = report.lines().rev().find_map(|line| {
        let line = line.trim().trim_matches('`').trim();
        line.strip_prefix("COVERAGE:").map(str::trim)
    });
    match line {
        Some(rest) => {
            let rest = rest.to_ascii_uppercase();
            rest.starts_with("NONE") && !rest.contains("NO TEST HARNESS")
        }
        None => true,
    }
}

/// Whether the diff changes code that a test could cover.
///
/// Test files and documentation are skipped. `working_tree_diff` prefixes its
/// sections, and untracked files only appear in `git status --porcelain`, so
/// both the status lines and the unified-diff headers are read. `.codape/` is
/// session metadata, not part of the change under review.
pub fn diff_touches_code(diff: &str) -> bool {
    let mut in_status = false;
    for line in diff.lines() {
        if let Some(section) = line.strip_prefix("### ") {
            in_status = section.starts_with("git status");
            continue;
        }
        let path = if in_status {
            if line.len() <= 3 {
                continue;
            }
            line[3..]
                .trim()
                .rsplit(" -> ")
                .next()
                .unwrap_or_default()
                .trim()
        } else if let Some(path) = line
            .strip_prefix("+++ b/")
            .or_else(|| line.strip_prefix("+++ "))
        {
            path.trim()
        } else {
            continue;
        };
        if path.is_empty() || path == "/dev/null" {
            continue;
        }
        if !looks_like_test_path(path) && !looks_like_doc_path(path) {
            return true;
        }
    }
    false
}

pub fn looks_like_test_path(path: &str) -> bool {
    let path = path.replace('\\', "/").to_lowercase();
    path.starts_with("test/")
        || path.starts_with("tests/")
        || path.starts_with("spec/")
        || path.starts_with("__tests__/")
        || path.contains("/test/")
        || path.contains("/tests/")
        || path.contains("/spec/")
        || path.contains("/__tests__/")
        || path.ends_with("_test.rs")
        || path.ends_with("_test.py")
        || path.ends_with("_test.go")
        || path.contains("_test.")
        || path.contains("_spec.")
        || path.contains(".test.")
        || path.contains(".spec.")
}

// The path is lowercased on the line below, so the comparison is already
// case-insensitive; the lint cannot see that.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
pub fn looks_like_doc_path(path: &str) -> bool {
    let path = path.replace('\\', "/").to_lowercase();
    path.starts_with("docs/")
        || path.ends_with(".md")
        || path.starts_with("readme")
        || path.starts_with("changelog")
        || path.starts_with("license")
        || path == ".codape/"
        || path.starts_with(".codape/")
}

/// Attach the review to the answer the run reports.
pub fn join_verification_report(answer: &str, report: &str) -> String {
    let mut out = answer.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str("Verification:\n");
    out.push_str(report.trim());
    out
}

/// The longest prefix of `text` that fits in `limit` bytes without splitting
/// a character.
pub fn truncate_on_char_boundary(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// One row's worth of a message: its first non-empty line, clipped to `limit`
/// characters.
///
/// A list row is a single line, and a message is not. Taking the first line
/// rather than the first `limit` characters keeps a code block from filling the
/// row with its fence, and the ellipsis says the row is a summary rather than
/// the message.
pub fn truncate_for_row(text: &str, limit: usize) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.chars().count() <= limit {
        return first.to_string();
    }
    let mut clipped: String = first.chars().take(limit).collect();
    clipped.push('…');
    clipped
}

/// Most consecutive auto-submitted turns one person-initiated turn may spawn.
///
/// A mod can queue a message with `$.session.submit(text)`; the turn loop
/// submits it as a normal user turn once the current one is idle. That turn
/// can itself fire hooks that queue more. This is the loop guard: a mod must
/// not be able to keep the session running forever. The counter resets when a
/// person submits a prompt.
pub const MAX_AUTO_MOD_TURNS: usize = 3;

/// Most queued mod messages drained in one person-initiated turn.
pub const MAX_MOD_PROMPTS_PER_TURN: usize = 8;

/// Below this many tool calls a session is a question, not a task, and does
/// not earn the test-suite nudge. A one-shot answer that read two files made
/// two calls; a benchmark task that built and ran a pipeline makes dozens.
const TEST_NUDGE_MIN_TOOL_CALLS: usize = 5;

/// Whether the session opted into the test-suite nudge.
///
/// Non-empty and not one of the negative spellings enables it; unset keeps it
/// off. The same switch convention as `CODAPE_DISABLE_ADOPT`.
pub fn test_nudge_enabled() -> bool {
    match std::env::var("CODAPE_HEADLESS_TEST_NUDGE") {
        Ok(value) => {
            let enabled = value.trim().to_ascii_lowercase();
            !matches!(enabled.as_str(), "" | "0" | "false" | "no")
        }
        Err(_) => false,
    }
}

/// Whether a session's transcript earns the one test-suite nudge.
///
/// The bar is deliberately blunt: enough tool calls to be real work, and not
/// one test-like command among them. A session that ran its own `pytest`
/// already meets the rule's spirit; a session that verified with self-built
/// scripts is the miss the nudge exists for. Pure so it can be tested
/// against a transcript without a turn loop.
pub fn session_needs_test_nudge(messages: &[Message]) -> bool {
    let calls = session_tool_call_count(messages);
    calls >= TEST_NUDGE_MIN_TOOL_CALLS && !session_ran_tests(messages)
}

/// Count tool calls across a transcript.
pub fn session_tool_call_count(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|m| matches!(m.content, MessageContent::ToolCall(_)))
        .count()
}

/// Whether any tool call in the transcript looks like a test run.
pub fn session_ran_tests(messages: &[Message]) -> bool {
    messages.iter().any(|m| match &m.content {
        MessageContent::ToolCall(call) => is_test_runner_call(call),
        _ => false,
    })
}

/// Whether a tool call would run a test suite.
///
/// Only shell calls are considered: the test runner's name has to appear in
/// the command line, and a dedicated test tool would not need the nudge.
fn is_test_runner_call(call: &codape_core::types::ToolCall) -> bool {
    let is_shell = matches!(
        call.name.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "sh"
    );
    if !is_shell {
        return false;
    }
    let command = call
        .input
        .get("command")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    looks_like_test_command(command)
}

/// Whether a shell command looks like it runs a test suite.
///
/// Substring matching over the lowercased command: a runner invoked through
/// a wrapper (`python -m pytest`, `npx jest`, `make -C build test`) still
/// carries its name, and the false-positive cost is a nudge that tells the
/// model to run the suite it was already running — harmless.
pub fn looks_like_test_command(command: &str) -> bool {
    const RUNNERS: [&str; 17] = [
        "pytest",
        "unittest",
        "go test",
        "cargo test",
        "npm test",
        "npm run test",
        "yarn test",
        "pnpm test",
        "npx jest",
        "vitest",
        "make test",
        "mvn test",
        "gradle test",
        "tox",
        "ctest",
        "run_tests",
        "test_outputs",
    ];
    let lowered = command.to_ascii_lowercase();
    RUNNERS.iter().any(|runner| lowered.contains(runner))
}

/// One thing the turn loop should do with mod submissions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModDrainAction {
    /// Submit this text as a user turn.
    Submit(String),
    /// Tell the person (as a system message) why nothing further is submitted.
    Notice(String),
}

/// Decide what to do with queued mod messages at an idle boundary.
///
/// Pure so the queue and the loop guard can be tested without a turn loop.
/// `auto_turns` counts consecutive turns already auto-submitted since the last
/// person-initiated prompt; `submitted_this_turn` counts messages already
/// drained in that same window. At most `MAX_AUTO_MOD_TURNS` submissions are
/// planned; a queue that cannot be drained is discarded with one notice, so a
/// mod cannot leave an unbounded backlog that replays later.
pub fn plan_mod_drain(
    queue: &mut std::collections::VecDeque<String>,
    auto_turns: usize,
    submitted_this_turn: usize,
) -> Vec<ModDrainAction> {
    let mut actions = Vec::new();
    if queue.is_empty() {
        return actions;
    }

    let auto_remaining = MAX_AUTO_MOD_TURNS.saturating_sub(auto_turns);
    let prompt_remaining = MAX_MOD_PROMPTS_PER_TURN.saturating_sub(submitted_this_turn);
    if auto_remaining == 0 || prompt_remaining == 0 {
        let dropped = queue.len();
        queue.clear();
        let reason = if auto_remaining == 0 {
            format!(
                "mod auto-turn limit reached ({MAX_AUTO_MOD_TURNS} consecutive \
                 auto-submitted turns)"
            )
        } else {
            format!("mod submission limit reached ({MAX_MOD_PROMPTS_PER_TURN} per turn)")
        };
        actions.push(ModDrainAction::Notice(format!(
            "{reason}; {dropped} queued mod message(s) dropped."
        )));
        return actions;
    }

    let take = auto_remaining.min(prompt_remaining).min(queue.len());
    for _ in 0..take {
        if let Some(text) = queue.pop_front() {
            actions.push(ModDrainAction::Submit(text));
        }
    }
    actions
}

/// What the terminal does with a key while a mod UI button is focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModUiKeyAction {
    FocusNext,
    FocusPrevious,
    Activate,
    ClearFocus,
}

/// Map a key to a mod UI action.
///
/// Ordinary typing returns `None`, so every character still reaches the input
/// line. With buttons present, `Tab` starts focus on the first button; once a
/// button is focused, `Tab`/`Shift+Tab` cycle, `Enter` activates and `Esc`
/// clears. While nothing is focused, `Shift+Tab` is left to the permission-mode
/// binding and `Enter` to the normal submit path.
pub fn mod_ui_key_action(
    code: crossterm::event::KeyCode,
    modifiers: crossterm::event::KeyModifiers,
    focused: Option<usize>,
    button_count: usize,
) -> Option<ModUiKeyAction> {
    use crossterm::event::{KeyCode, KeyModifiers};

    if button_count == 0 {
        return None;
    }
    let shift_tab = matches!(code, KeyCode::BackTab)
        || (matches!(code, KeyCode::Tab) && modifiers.contains(KeyModifiers::SHIFT));
    match code {
        KeyCode::BackTab | KeyCode::Tab if shift_tab => {
            focused.is_some().then_some(ModUiKeyAction::FocusPrevious)
        }
        KeyCode::Tab => Some(ModUiKeyAction::FocusNext),
        KeyCode::Enter => focused.is_some().then_some(ModUiKeyAction::Activate),
        KeyCode::Esc => focused.is_some().then_some(ModUiKeyAction::ClearFocus),
        _ => None,
    }
}

/// The nudge for a run that stopped with a required deliverable unfinished.
///
/// The two kinds are named separately because they need different answers. A missing
/// file is a delivery failure and wants "write your best version now"; a field that
/// reads `unknown` is a reasoning failure, and telling that model to write its best
/// guess is precisely the wrong instruction — it produces a second placeholder, or
/// worse an invented number.
fn unfinished_artifact_reminder(missing: &[String], hedged: &[String]) -> String {
    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!(
            "missing: {}. Produce it now from what you already have: write the best version that \
             meets the stated format to that path, then confirm it exists and is not empty",
            missing.join("; ")
        ));
    }
    if !hedged.is_empty() {
        parts.push(format!(
            "answered with a placeholder instead of a value: {}. Replace each one with what the \
             data you already have supports — derive it, and if the request needs a computation \
             you have not run, run it now. Do not answer with another hedge, and do not invent a \
             number you cannot support",
            hedged.join("; ")
        ));
    }
    format!(
        "The turn ended, but the request's deliverable is not yet an answer — {}. Do not start a \
         new search or change approach.",
        parts.join("; and ")
    )
}

impl ReplLoop {}

#[cfg(test)]
mod reminder_tests {
    use super::unfinished_artifact_reminder;

    #[test]
    fn a_missing_file_is_asked_for_a_delivery_not_a_guess() {
        let text = unfinished_artifact_reminder(&["/app/out.json".to_string()], &[]);
        assert!(text.contains("missing: /app/out.json"), "{text}");
        assert!(text.contains("write the best version"), "{text}");
        assert!(!text.contains("placeholder"), "no hedge was found: {text}");
    }

    #[test]
    fn a_hedged_field_is_asked_to_derive_and_not_to_guess() {
        let hedged = vec!["/app/out.json (glycan_name reads \"not-applicable\")".to_string()];
        let text = unfinished_artifact_reminder(&[], &hedged);
        assert!(text.contains("answered with a placeholder"), "{text}");
        assert!(text.contains("derive"), "{text}");
        // The wording that would make it worse: telling a model to guess when it
        // should compute.
        assert!(!text.contains("write the best version"), "{text}");
    }

    #[test]
    fn both_kinds_are_named_in_one_nudge() {
        let text = unfinished_artifact_reminder(
            &["/a".to_string()],
            &["/b (x reads \"unknown\")".to_string()],
        );
        assert!(
            text.contains("missing: /a") && text.contains("/b"),
            "{text}"
        );
    }
}

#[cfg(test)]
mod watchdog_tests {
    use super::watchdog_should_fire;

    #[test]
    fn unarmed_watchdog_never_fires() {
        assert!(!watchdog_should_fire(0, false, u64::MAX));
    }

    #[test]
    fn approval_stands_it_down_at_any_time() {
        assert!(!watchdog_should_fire(1_000, true, 9_999_999));
    }

    #[test]
    fn it_fires_only_once_the_grace_is_spent() {
        assert!(!watchdog_should_fire(2_000, false, 1_999));
        assert!(watchdog_should_fire(2_000, false, 2_000));
        assert!(watchdog_should_fire(2_000, false, 2_001));
    }
}
