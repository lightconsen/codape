//! The worker thread: QuickJS lives here, and so does the realm that holds
//! one mod's hooks and the state the engine keeps between calls.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rquickjs::{Array, Context, Persistent, Runtime as QuickJsRuntime};

use super::bridge::{
    InnerCall, PendingInner, budget_error, failure_result, merge_with_inner, run_activation,
    run_chain,
};
use super::downstream::{DOWNSTREAM_BUDGET_FALLBACK, DownstreamPool};
use super::{
    ActivateReply, InitOutcome, MAX_STACK_SIZE, MIN_MEMORY_LIMIT, MIN_STACK_SIZE, Reply, Request,
    WorkerConfig, WorkerHook, WorkerRequest, event_matches, install_main_harness, is_gating_event,
    load_mod_in_realm, matcher_matches,
};

/// Start a worker thread and wait until it has loaded the mods.
pub(super) fn spawn_worker(
    config: Arc<WorkerConfig>,
    downstream: Arc<DownstreamPool>,
) -> Result<(mpsc::Sender<WorkerRequest>, InitOutcome), String> {
    let (sender, receiver) = mpsc::channel();
    let (init_sender, init_receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("codape-mods".to_string())
        // The engine's stack limit is checked against the thread's stack, so
        // the thread must be comfortably larger than `max_stack_size` (4 MiB
        // by default). Rust's 2 MiB default would abort before QuickJS could
        // raise its catchable "stack size exceeded" error.
        .stack_size(16 * 1024 * 1024)
        .spawn(move || worker_main(config, downstream, &receiver, &init_sender))
        .map_err(|error| format!("could not start the mod worker: {error}"))?;

    match init_receiver.recv() {
        Ok(Ok(outcome)) => Ok((sender, outcome)),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("the mod worker stopped during loading".to_string()),
    }
}

pub(super) fn worker_main(
    config: Arc<WorkerConfig>,
    downstream: Arc<DownstreamPool>,
    receiver: &mpsc::Receiver<WorkerRequest>,
    init: &mpsc::SyncSender<Result<InitOutcome, String>>,
) {
    let mut state = match WorkerState::load(config, downstream) {
        Ok(state) => state,
        Err(error) => {
            let _ = init.send(Err(error));
            return;
        }
    };

    let outcome = InitOutcome {
        hooks: state.hooks.clone(),
        load_errors: state.load_errors.clone(),
        mod_errors: state.mod_errors.clone(),
    };
    if init.send(Ok(outcome)).is_err() {
        return;
    }

    while let Ok(request) = receiver.recv() {
        match request {
            WorkerRequest::Fire(request) => {
                let reply = state.fire(&request);
                let _ = request.reply.send(reply);
            }
            WorkerRequest::Activate(request) => {
                let reply = state.activate(&request.id);
                let _ = request.reply.send(reply);
            }
        }
    }
}

/// The interrupt deadline shared by the caller and the engine.
///
/// The worker sets it before each call and clears it afterwards. While it is
/// set, QuickJS calls [`Deadline::expired`] periodically; the first call that
/// is past the deadline makes QuickJS raise an uncatchable exception and
/// return control to the worker, which reports the timeout.
#[derive(Debug, Clone, Default)]
pub(super) struct Deadline(Arc<Mutex<DeadlineState>>);

#[derive(Debug, Default)]
pub(super) struct DeadlineState {
    pub(super) deadline: Option<Instant>,
    /// Set by the interrupt handler; read after the engine returns.
    pub(super) interrupted: bool,
}

impl Deadline {
    /// Start a call with `budget` of wall-clock time.
    pub(super) fn begin(&self, budget: Duration) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.deadline = Instant::now().checked_add(budget);
        state.interrupted = false;
    }

    /// The interrupt handler's check. Returns `true` once the deadline passes.
    pub(super) fn expired(&self) -> bool {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired = state
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        if expired {
            state.interrupted = true;
        }
        expired
    }

    /// Time left before the deadline, or `None` when no call is in flight.
    ///
    /// Used to bound the native hop into the downstream executor: QuickJS can
    /// interrupt JavaScript, but not a Rust `block_on`, so that hop gets the
    /// same budget and returns at the deadline instead of being abandoned.
    pub(super) fn remaining(&self) -> Option<Duration> {
        let state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// Mark the call as over budget from the host side.
    ///
    /// Used when the worker is waiting on a native hop rather than running
    /// JavaScript: the deadline has passed, so the next JavaScript the engine
    /// executes must be interrupted, and the call is reported as timed out.
    pub(super) fn expire(&self) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.deadline = Some(Instant::now());
        state.interrupted = true;
    }

    /// Finish a call and report whether the engine interrupted it.
    pub(super) fn end(&self) -> bool {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.deadline = None;
        std::mem::take(&mut state.interrupted)
    }
}

/// The engine (one QuickJS runtime and one realm per mod) confined to the
/// worker thread.
///
/// Fields drop in declaration order, so the contexts (and the values they
/// own) are released before the runtime that created them.
pub(super) struct Engine {
    pub(super) main: Context,
    /// Keeps each mod's realm alive: the main harness stores functions that
    /// were created in those realms.
    #[allow(dead_code)]
    pub(super) mods: Vec<Context>,
    /// Owns the runtime. The contexts hold clones, so this field is what keeps
    /// it alive until they have all been dropped.
    #[allow(dead_code)]
    pub(super) js: QuickJsRuntime,
}

/// Everything a successful load produced.
pub(super) struct EngineLoad {
    pub(super) engine: Engine,
    pub(super) hooks: Vec<WorkerHook>,
    pub(super) load_errors: Vec<String>,
    pub(super) mod_errors: Vec<Option<String>>,
    pub(super) mod_names: Vec<String>,
}

impl Engine {
    /// Create the runtime, apply its limits, and load every mod in its own
    /// realm.
    ///
    /// A per-mod failure is reported in [`EngineLoad`] and does not fail the
    /// whole load. Fatal failures (the runtime cannot start, the main harness
    /// cannot be installed, or a registration array cannot be stored) abort.
    pub(super) fn build(config: &WorkerConfig, deadline: &Deadline) -> Result<EngineLoad, String> {
        let js = QuickJsRuntime::new()
            .map_err(|error| format!("could not start the JavaScript runtime: {error}"))?;
        // The heap cap is the one limit the engine enforces on every
        // allocation, including a single large native one.
        let memory_limit = config.limits.memory_limit.max(MIN_MEMORY_LIMIT);
        js.set_memory_limit(memory_limit);
        // Keep the engine's stack well below the worker thread's native stack
        // (16 MiB). QuickJS treats a limit above 16 MiB as "unlimited".
        let stack = config
            .limits
            .max_stack_size
            .clamp(MIN_STACK_SIZE, MAX_STACK_SIZE);
        js.set_max_stack_size(stack);
        if config.limits.gc_threshold > 0 {
            // Keep the GC threshold below the heap cap, or the engine could hit
            // the cap between collections.
            let gc = config
                .limits
                .gc_threshold
                .min(memory_limit / 2)
                .max(64 * 1024);
            js.set_gc_threshold(gc);
        }
        let interrupt = deadline.clone();
        js.set_interrupt_handler(Some(Box::new(move || interrupt.expired())));

        let main = Context::full(&js)
            .map_err(|error| format!("could not create the JavaScript context: {error}"))?;
        main.with(|ctx| install_main_harness(&ctx))
            .map_err(|error| format!("could not install the runtime harness: {error}"))?;

        let mut mods = Vec::new();
        let mut hooks = Vec::new();
        let mut load_errors = Vec::new();
        let mut mod_errors = Vec::new();
        let mut mod_names = Vec::new();

        for source in &config.mods {
            let mod_context =
                Context::full(&js).map_err(|error| format!("could not create a realm: {error}"))?;
            // Loading runs mod top-level code, so it gets the same wall-clock
            // protection as a hook. A top-level infinite loop is skipped as a
            // load error instead of hanging the session.
            deadline.begin(config.limits.hook_timeout);
            let loaded = mod_context.with(|ctx| load_mod_in_realm(&ctx, source, &config.session));
            let load_timed_out = deadline.end();
            let loaded = if load_timed_out {
                Err(budget_error(&config.limits, "mod load"))
            } else {
                loaded
            };
            match loaded {
                Ok(loaded) => {
                    let mod_index = mod_names.len();
                    push_registrations(&main, &loaded)?;
                    // `hook_index` is the index within the mod's registration
                    // array, which the harness uses to look the hook up again.
                    for (hook_index, (event, matcher)) in loaded.hooks.into_iter().enumerate() {
                        hooks.push(WorkerHook {
                            mod_index,
                            hook_index,
                            event,
                            matcher,
                        });
                    }
                    mod_names.push(source.name.clone());
                    mod_errors.push(None);
                    mods.push(mod_context);
                }
                Err(error) => {
                    load_errors.push(format!("{}: {error}", source.path.display()));
                    mod_errors.push(Some(error));
                }
            }
        }

        Ok(EngineLoad {
            engine: Self { main, mods, js },
            hooks,
            load_errors,
            mod_errors,
            mod_names,
        })
    }
}

/// Store one mod's registration and activation arrays in the main realm's
/// registry.
pub(super) fn push_registrations(main: &Context, loaded: &LoadedMod) -> Result<(), String> {
    main.with(|ctx| {
        let registry: Array = ctx
            .globals()
            .get("__codapeMods")
            .map_err(|error| format!("could not read the runtime harness: {error}"))?;
        let registrations = loaded
            .registrations
            .clone()
            .restore(&ctx)
            .map_err(|error| format!("could not register a mod: {error}"))?;
        registry
            .set(registry.len(), registrations)
            .map_err(|error| format!("could not register a mod: {error}"))?;

        let activation_registry: Array = ctx
            .globals()
            .get("__codapeActivations")
            .map_err(|error| format!("could not read the runtime activation registry: {error}"))?;
        let activations = loaded
            .activations
            .clone()
            .restore(&ctx)
            .map_err(|error| format!("could not register a mod's UI handlers: {error}"))?;
        activation_registry
            .set(activation_registry.len(), activations)
            .map_err(|error| format!("could not register a mod's UI handlers: {error}"))?;
        Ok(())
    })
}

/// The worker thread's engine state.
pub(super) struct WorkerState {
    pub(super) config: Arc<WorkerConfig>,
    /// Runs the configured hooks reached through `next()`, off this thread.
    pub(super) downstream: Arc<DownstreamPool>,
    pub(super) deadline: Deadline,
    /// `None` after the engine was interrupted (or failed to rebuild), so the
    /// next request starts from a fresh runtime and reloads the mods.
    pub(super) engine: Option<Engine>,
    pub(super) hooks: Vec<WorkerHook>,
    pub(super) load_errors: Vec<String>,
    /// Per-mod load errors, aligned with the configured mod order.
    pub(super) mod_errors: Vec<Option<String>>,
    pub(super) mod_names: Vec<String>,
}

impl WorkerState {
    /// Build the runtime, one realm per mod, and the flattened hook list.
    pub(super) fn load(
        config: Arc<WorkerConfig>,
        downstream: Arc<DownstreamPool>,
    ) -> Result<Self, String> {
        let deadline = Deadline::default();
        let loaded = Engine::build(&config, &deadline)?;
        Ok(Self {
            config,
            downstream,
            deadline,
            engine: Some(loaded.engine),
            hooks: loaded.hooks,
            load_errors: loaded.load_errors,
            mod_errors: loaded.mod_errors,
            mod_names: loaded.mod_names,
        })
    }

    /// Make sure an engine is installed, rebuilding it after an interrupt.
    ///
    /// QuickJS can be reused after an interrupt, but the interrupted hook may
    /// have left its own realm half-mutated. Rebuilding gives the next call a
    /// clean heap and fresh mod state, and makes the recovery explicit. The
    /// loaded hook metadata is unchanged: the same files are loaded from the
    /// same configuration.
    pub(super) fn ensure_engine(&mut self) -> Result<(), String> {
        if self.engine.is_none() {
            let loaded = Engine::build(&self.config, &self.deadline)?;
            self.engine = Some(loaded.engine);
        }
        Ok(())
    }

    /// Run every matching JavaScript hook for one request.
    pub(super) fn fire(&mut self, request: &Request) -> Reply {
        if let Err(error) = self.ensure_engine() {
            return Reply {
                result: failure_result(&request.event, error),
                timed_out: false,
            };
        }

        let context_json = serde_json::to_string(&request.context).unwrap_or_else(|_| "{}".into());
        let chain = self.chain_json(request);
        let budget_message = budget_error(&self.config.limits, "hook");
        let inner = Rc::new(InnerCall {
            downstream: Arc::clone(&self.downstream),
            inner: request.inner.clone(),
            deadline: self.deadline.clone(),
            budget_message: budget_message.clone(),
            called: AtomicBool::new(false),
            pending: PendingInner::default(),
        });

        self.deadline.begin(self.config.limits.hook_timeout);
        let outcome = {
            let engine = self.engine.as_ref().expect("engine was just ensured");
            engine.main.with(|ctx| {
                let outcome = run_chain(&ctx, &chain, &context_json, request, &inner);
                // Drop any promise still held while the runtime is alive: a
                // `Persistent` must not outlive its runtime.
                inner.pending.cancel_all();
                outcome
            })
        };
        let timed_out = self.deadline.end();
        if timed_out {
            self.engine = None;
        }

        match outcome {
            Ok(mut result) => {
                // A hook that caught the deadline rejection and returned
                // normally still exceeded the budget; do not let it look like
                // a completed call.
                if timed_out {
                    result.failed = true;
                    if !result
                        .errors
                        .iter()
                        .any(|error| error.contains("wall-clock budget"))
                    {
                        result.errors.push(budget_message);
                    }
                }
                if result.failed && is_gating_event(&request.event) {
                    result.stop = true;
                }
                Reply { result, timed_out }
            }
            Err(error) => {
                let message = if timed_out {
                    budget_error(&self.config.limits, "hook")
                } else {
                    error
                };
                let mut result = failure_result(&request.event, message);
                // An engine error aborts the whole harness call, so the chain
                // may not have reached its inner-executor step. Preserve the
                // old behaviour for a non-gating event: run the downstream
                // executor once with the request input when it never ran.
                // A timeout does not: the downstream work is what may have
                // outlived the budget, and re-running it would ignore that.
                if !timed_out
                    && !result.stop
                    && !inner.called.load(Ordering::SeqCst)
                    && let Some(executor) = &request.inner
                {
                    let budget = self
                        .deadline
                        .remaining()
                        .unwrap_or(DOWNSTREAM_BUDGET_FALLBACK);
                    let inner_result = self.downstream.run(
                        budget,
                        executor,
                        &request.event,
                        &request.input,
                        &request.context,
                    );
                    result = merge_with_inner(result, inner_result);
                }
                Reply { result, timed_out }
            }
        }
    }

    /// Run the handler registered for one button id.
    pub(super) fn activate(&mut self, id: &str) -> ActivateReply {
        if let Err(error) = self.ensure_engine() {
            return ActivateReply {
                result: Err(error),
                timed_out: false,
            };
        }

        let budget_message = budget_error(&self.config.limits, "activation handler");
        self.deadline.begin(self.config.limits.hook_timeout);
        let outcome = {
            let engine = self.engine.as_ref().expect("engine was just ensured");
            engine.main.with(|ctx| {
                run_activation(&ctx, id, &self.deadline, &self.downstream, &budget_message)
            })
        };
        let timed_out = self.deadline.end();
        if timed_out {
            self.engine = None;
        }

        let result = match outcome {
            // `Ok(Err(..))` is the handler's own error message, already
            // formatted by the harness.
            Ok(result) => result,
            Err(error) => Err(if timed_out {
                budget_error(&self.config.limits, "activation handler")
            } else {
                error
            }),
        };
        ActivateReply { result, timed_out }
    }

    /// The matching hooks, in registration order, as the harness reads them.
    pub(super) fn chain_json(&self, request: &Request) -> String {
        let hooks: Vec<serde_json::Value> = self
            .hooks
            .iter()
            .filter(|hook| {
                event_matches(&hook.event, &request.event)
                    && matcher_matches(&hook.matcher, &request.input)
            })
            .map(|hook| {
                serde_json::json!({
                    "m": hook.mod_index,
                    "h": hook.hook_index,
                    "name": self
                        .mod_names
                        .get(hook.mod_index)
                        .map_or("<unknown>", String::as_str),
                })
            })
            .collect();
        serde_json::to_string(&hooks).unwrap_or_else(|_| "[]".to_string())
    }
}

/// What one evaluated mod left behind in its realm.
pub(super) struct LoadedMod {
    /// The mod's `on(...)` registrations.
    pub(super) registrations: Persistent<Array<'static>>,
    /// The mod's `$.ui.onActivate(...)` registrations.
    pub(super) activations: Persistent<Array<'static>>,
    /// `(event, matcher)` per registration, in registration order.
    pub(super) hooks: Vec<(String, String)>,
}
