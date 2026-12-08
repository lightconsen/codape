//! Running `next()` executors off the worker thread.
//!
//! A downstream executor is native work outside QuickJS. The engine can
//! interrupt JavaScript and a timer can stop a future that yields, but
//! neither can stop a future that blocks inside a single poll.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use codape_core::hook_executor::{HookExecutor, HookFireResult};

use crate::{DEFAULT_TIMEOUT_BREAKER_LIMIT, MODS_TIMEOUT_LIMIT_ENV};

/// Resolve the breaker threshold from the environment, falling back to the
/// default. A value of `0` disables the breaker.
pub(super) fn configured_timeout_breaker_limit() -> usize {
    std::env::var(MODS_TIMEOUT_LIMIT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_TIMEOUT_BREAKER_LIMIT)
}

/// Budget for the downstream executor when no call deadline is in force.
///
/// This is the path where mods are disabled and the caller runs the inner
/// executor directly; it still must not hang forever.
pub(super) const DOWNSTREAM_BUDGET_FALLBACK: Duration = Duration::from_secs(5);

/// Environment variable that overrides the consecutive downstream-timeout cap.
pub(super) const DOWNSTREAM_ABANDON_LIMIT_ENV: &str = "CODAPE_DOWNSTREAM_TIMEOUT_LIMIT";

/// How many consecutive downstream timeouts the pool tolerates before it stops
/// running the configured hooks for the rest of the session.
///
/// Each abandoned runner is a thread that cannot be reclaimed, so this is a
/// bound on that leak. `0` disables the cap.
pub(super) const DEFAULT_DOWNSTREAM_ABANDON_LIMIT: usize = 8;

/// Resolve the downstream-timeout cap from the environment.
pub(super) fn configured_abandon_limit() -> usize {
    std::env::var(DOWNSTREAM_ABANDON_LIMIT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_DOWNSTREAM_ABANDON_LIMIT)
}

/// One downstream-executor call handed to a [`DownstreamPool`] runner.
pub(super) struct DownstreamJob {
    /// Identifies the pending promise for [`Delivery::Shared`].
    pub(super) id: u64,
    pub(super) inner: Arc<dyn HookExecutor>,
    pub(super) event: String,
    pub(super) input: String,
    pub(super) context: HashMap<String, String>,
    pub(super) delivery: Delivery,
    /// Fires when the caller's budget runs out. A yielding executor is
    /// dropped at that point; one that blocks inside a single poll cannot be
    /// stopped and is dropped when it eventually returns.
    pub(super) cancel: tokio::sync::oneshot::Receiver<()>,
}

/// Where a finished downstream call is reported.
pub(super) enum Delivery {
    /// A caller that is blocked on this one call (the disabled-mods path and
    /// the fatal-harness fallback).
    Direct(mpsc::SyncSender<HookFireResult>),
    /// The worker's promise driver, keyed by [`DownstreamJob::id`].
    Shared(mpsc::Sender<DownstreamCompletion>),
}

/// A finished downstream call waiting to be handed to a pending promise.
pub(super) struct DownstreamCompletion {
    pub(super) id: u64,
    pub(super) result: HookFireResult,
}

/// Runs downstream executors on threads this module owns.
///
/// `next()` runs the configured settings hooks, which are native work outside
/// QuickJS. The engine can interrupt JavaScript and a timer can stop a future
/// that yields, but neither can stop a future that blocks the thread inside a
/// single poll. Running the executor here means the worker thread only ever
/// waits with a bounded `recv_timeout`: a downstream run that outlives the
/// budget is abandoned on the runner thread, and the worker keeps its realm,
/// its module state and its ability to answer later calls.
///
/// A runner is never shared with a call that may still be blocked: after a
/// timeout the pool forgets it, so the next call starts a fresh thread instead
/// of queueing behind a stuck one. A forgotten thread exits on its own once
/// its blocking call returns.
///
/// A thread stuck in a blocking call cannot be reclaimed, so repeated
/// abandonments would leak one thread each. The pool therefore counts
/// consecutive timeouts and, at the limit, stops starting runners for the rest
/// of the session. A successful call resets the count; the settings hooks are
/// reported as disabled rather than every later call paying the full budget.
pub(super) struct DownstreamPool {
    runner: Mutex<Option<mpsc::Sender<DownstreamJob>>>,
    completions: mpsc::Sender<DownstreamCompletion>,
    completed: Mutex<mpsc::Receiver<DownstreamCompletion>>,
    /// Consecutive abandoned runners. Reset by any successful call.
    abandoned: AtomicUsize,
    /// `0` disables the cap.
    abandon_limit: usize,
}

impl std::fmt::Debug for DownstreamPool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DownstreamPool")
            .finish_non_exhaustive()
    }
}

impl DownstreamPool {
    pub(super) fn new() -> Self {
        Self::with_abandon_limit(configured_abandon_limit())
    }

    pub(super) fn with_abandon_limit(abandon_limit: usize) -> Self {
        let (completions, completed) = mpsc::channel();
        Self {
            runner: Mutex::new(None),
            completions,
            completed: Mutex::new(completed),
            abandoned: AtomicUsize::new(0),
            abandon_limit,
        }
    }

    /// Why the pool refuses to run the downstream hooks, if it does.
    pub(super) fn disabled_reason(&self) -> Option<String> {
        if self.abandon_limit == 0 {
            return None;
        }
        let count = self.abandoned.load(Ordering::SeqCst);
        (count >= self.abandon_limit).then(|| {
            format!(
                "the downstream hook executor timed out {count} times in a row; \
                 settings hooks are disabled for the rest of this session"
            )
        })
    }

    /// Count one abandoned runner and stop reusing it.
    pub(super) fn abandon_runner(&self) {
        self.abandoned.fetch_add(1, Ordering::SeqCst);
        self.forget_runner();
    }

    /// A call the downstream executor answered resets the consecutive count.
    pub(super) fn record_success(&self) {
        self.abandoned.store(0, Ordering::SeqCst);
    }

    /// Queue `inner` for the runner thread without waiting for it.
    ///
    /// Returns the cancel handle the caller keeps so it can stop a
    /// cooperative executor at its deadline.
    pub(super) fn submit(
        &self,
        id: u64,
        inner: &Arc<dyn HookExecutor>,
        event: &str,
        input: &str,
        context: &HashMap<String, String>,
    ) -> Result<tokio::sync::oneshot::Sender<()>, String> {
        if let Some(reason) = self.disabled_reason() {
            return Err(reason);
        }
        let (cancel_sender, cancel) = tokio::sync::oneshot::channel();
        self.dispatch(DownstreamJob {
            id,
            inner: Arc::clone(inner),
            event: event.to_string(),
            input: input.to_string(),
            context: context.clone(),
            delivery: Delivery::Shared(self.completions.clone()),
            cancel,
        })?;
        Ok(cancel_sender)
    }

    /// Wait at most `timeout` for any queued completion.
    pub(super) fn wait(&self, timeout: Duration) -> Option<DownstreamCompletion> {
        let completed = self
            .completed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        completed.recv_timeout(timeout).ok()
    }

    /// Run `inner` on a runner thread, waiting at most `budget` for its reply.
    pub(super) fn run(
        &self,
        budget: Duration,
        inner: &Arc<dyn HookExecutor>,
        event: &str,
        input: &str,
        context: &HashMap<String, String>,
    ) -> HookFireResult {
        // Nothing would be left to wait for, and the job would run unobserved.
        if budget.is_zero() {
            return downstream_budget_failure();
        }
        if let Some(reason) = self.disabled_reason() {
            return HookFireResult {
                failed: true,
                errors: vec![reason],
                ..HookFireResult::default()
            };
        }
        let (reply_sender, reply_receiver) = mpsc::sync_channel(1);
        let (cancel_sender, cancel_receiver) = tokio::sync::oneshot::channel();
        let job = DownstreamJob {
            id: 0,
            inner: Arc::clone(inner),
            event: event.to_string(),
            input: input.to_string(),
            context: context.clone(),
            delivery: Delivery::Direct(reply_sender),
            cancel: cancel_receiver,
        };
        if let Err(error) = self.dispatch(job) {
            return HookFireResult {
                failed: true,
                errors: vec![error],
                ..HookFireResult::default()
            };
        }

        match reply_receiver.recv_timeout(budget) {
            Ok(result) => {
                self.record_success();
                result
            }
            Err(RecvTimeoutError::Timeout) => {
                // Let a cooperative executor stop where it is. The runner is
                // not reused either way: it may be blocked on native code.
                let _ = cancel_sender.send(());
                self.abandon_runner();
                downstream_budget_failure()
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.forget_runner();
                HookFireResult {
                    failed: true,
                    errors: vec![
                        "the downstream hook executor stopped without reporting a result"
                            .to_string(),
                    ],
                    ..HookFireResult::default()
                }
            }
        }
    }

    /// Hand `job` to the live runner, replacing a runner that has exited.
    pub(super) fn dispatch(&self, job: DownstreamJob) -> Result<(), String> {
        let mut runner = self
            .runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let job = match runner.as_ref() {
            Some(sender) => match sender.send(job) {
                Ok(()) => return Ok(()),
                // The runner exited (or is exiting); its channel lost the job.
                Err(mpsc::SendError(job)) => job,
            },
            None => job,
        };
        let result = Self::spawn_runner(&mut runner, job);
        drop(runner);
        result
    }

    /// Start a runner thread and queue `job` on it.
    pub(super) fn spawn_runner(
        runner: &mut Option<mpsc::Sender<DownstreamJob>>,
        job: DownstreamJob,
    ) -> Result<(), String> {
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("codape-mods-downstream".to_string())
            .spawn(move || downstream_main(&receiver))
            .map_err(|error| format!("could not start the downstream hook runner: {error}"))?;
        sender.send(job).map_err(|_| {
            "the downstream hook runner stopped before the call was sent".to_string()
        })?;
        *runner = Some(sender);
        Ok(())
    }

    /// Stop reusing the current runner. It exits when its own call returns.
    pub(super) fn forget_runner(&self) {
        let mut runner = self
            .runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *runner = None;
    }
}

/// The runner thread: one current-thread runtime, one job at a time.
pub(super) fn downstream_main(receiver: &mpsc::Receiver<DownstreamJob>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let message = format!("could not start the downstream hook runtime: {error}");
            while let Ok(job) = receiver.recv() {
                let result = HookFireResult {
                    failed: true,
                    errors: vec![message.clone()],
                    ..HookFireResult::default()
                };
                deliver(job.delivery, job.id, result);
            }
            return;
        }
    };

    while let Ok(job) = receiver.recv() {
        let DownstreamJob {
            id,
            inner,
            event,
            input,
            context,
            delivery,
            cancel,
        } = job;
        let result = runtime.block_on(async {
            tokio::select! {
                result = inner.fire_hook(&event, &input, &context) => Some(result),
                _ = cancel => None,
            }
        });
        if let Some(result) = result {
            deliver(delivery, id, result);
        }
    }
}

/// Report one finished call to whichever caller asked for it.
pub(super) fn deliver(delivery: Delivery, id: u64, result: HookFireResult) {
    match delivery {
        Delivery::Direct(reply) => {
            let _ = reply.send(result);
        }
        Delivery::Shared(completions) => {
            let _ = completions.send(DownstreamCompletion { id, result });
        }
    }
}

pub(super) fn downstream_budget_failure() -> HookFireResult {
    HookFireResult {
        failed: true,
        errors: vec![
            "the downstream hook executor did not finish within the wall-clock budget".to_string(),
        ],
        ..HookFireResult::default()
    }
}

/// Run the downstream executor once while mods are disabled.
///
/// The normal path runs the inner executor through the worker's
/// [`DownstreamPool`]. With the worker gone, the caller uses the runtime's own
/// pool, so a blocked executor still cannot hold the calling thread past
/// [`DOWNSTREAM_BUDGET_FALLBACK`].
pub(super) fn run_inner_without_worker(
    downstream: &DownstreamPool,
    inner: &Arc<dyn HookExecutor>,
    event: &str,
    input: &str,
    context: &HashMap<String, String>,
) -> HookFireResult {
    downstream.run(DOWNSTREAM_BUDGET_FALLBACK, inner, event, input, context)
}
