//! The Rust side of the QuickJS bridge: reading hook and activation
//! results, and driving the promise a hook's `next()` waits on.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use codape_core::hook_executor::{HookExecutor, HookFireResult};
use rquickjs::{Ctx, Function, Object, Persistent, Value};

use super::worker::Deadline;
use super::{DownstreamPool, ModLimits, Request, is_gating_event, parse_ui_elements};

/// Read a string property, or `None` when it is missing or not a string.
pub(super) fn string_property(object: &Object<'_>, name: &str) -> Option<String> {
    let value = object.get::<_, Option<Value>>(name).ok().flatten()?;
    value.as_string().and_then(|string| string.to_string().ok())
}

/// One `next()` call the hook is waiting on.
pub(super) struct PendingEntry {
    pub(super) resolve: Persistent<Function<'static>>,
    pub(super) reject: Persistent<Function<'static>>,
    /// Stops a cooperative downstream run when the budget expires.
    pub(super) cancel: Option<tokio::sync::oneshot::Sender<()>>,
}

/// The promises an in-flight chain is suspended on.
#[derive(Default)]
pub(super) struct PendingInner {
    pub(super) next_id: AtomicU64,
    pub(super) entries: Mutex<HashMap<u64, PendingEntry>>,
}

impl PendingInner {
    pub(super) fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(super) fn insert(
        &self,
        id: u64,
        resolve: Persistent<Function<'static>>,
        reject: Persistent<Function<'static>>,
        cancel: tokio::sync::oneshot::Sender<()>,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.insert(
            id,
            PendingEntry {
                resolve,
                reject,
                cancel: Some(cancel),
            },
        );
    }

    pub(super) fn take(&self, id: u64) -> Option<PendingEntry> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.remove(&id)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Stop cooperative work and drop the promises without settling them.
    ///
    /// Used when the chain ends for a reason other than the deadline; the
    /// caller's result already reports that failure.
    pub(super) fn cancel_all(&self) {
        let entries = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *entries)
        };
        for entry in entries.into_values() {
            if let Some(cancel) = entry.cancel {
                let _ = cancel.send(());
            }
        }
    }

    /// Reject every awaited call and stop cooperative work.
    ///
    /// The map is drained before any JavaScript runs, so a rejection handler
    /// that calls `next()` again starts from a clean state.
    pub(super) fn reject_all(&self, ctx: &Ctx<'_>, message: &str) {
        let entries = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *entries)
        };
        for entry in entries.into_values() {
            if let Some(cancel) = entry.cancel {
                let _ = cancel.send(());
            }
            if let Ok(reject) = entry.reject.restore(ctx) {
                let _ = reject.call::<_, ()>((message.to_string(),));
            }
        }
    }
}

/// The inner executor the JavaScript chain runs at its end.
pub(super) struct InnerCall {
    pub(super) downstream: Arc<DownstreamPool>,
    pub(super) inner: Option<Arc<dyn HookExecutor>>,
    /// The call's shared deadline, so the native hop is bounded like the JS.
    pub(super) deadline: Deadline,
    /// The message a `next()` rejected at the deadline carries.
    pub(super) budget_message: String,
    /// Whether the executor was already reached, so a fatal harness error
    /// cannot make [`WorkerState::fire`] run it a second time.
    pub(super) called: AtomicBool,
    /// `next()` calls waiting on the downstream executor.
    pub(super) pending: PendingInner,
}

/// The result object shape the harness merges, as JSON.
pub(super) fn inner_result_json(result: &HookFireResult) -> String {
    serde_json::json!({
        "stop": result.stop,
        "updatedInput": result.updated_input,
        "updatedToolOutput": result.updated_tool_output,
        "watchPaths": result.watch_paths,
        "errors": result.errors,
        "failed": result.failed,
        "ui": result.ui,
        "pendingPrompts": result.pending_prompts,
        "panelUpdates": result.panel_updates,
    })
    .to_string()
}

/// Queue the downstream executor and hand its promise back to JavaScript.
///
/// This is the native side of `next()`: it returns immediately, and the
/// worker resolves the promise when the runner thread answers.
pub(super) fn start_inner<'js>(
    ctx: &Ctx<'js>,
    call: &Rc<InnerCall>,
    event: &str,
    input: &str,
    context_json: &str,
    resolve: Function<'js>,
    reject: Function<'js>,
) -> rquickjs::Result<()> {
    call.called.store(true, Ordering::SeqCst);
    let Some(inner) = call.inner.clone() else {
        return resolve.call::<_, ()>((inner_result_json(&HookFireResult::default()),));
    };
    // A call with no time left would be abandoned before it can answer, and
    // spawning a thread for it would only leak that thread.
    if call
        .deadline
        .remaining()
        .is_some_and(|remaining| remaining.is_zero())
    {
        return reject.call::<_, ()>((call.budget_message.clone(),));
    }
    let context: HashMap<String, String> = serde_json::from_str(context_json).unwrap_or_default();
    let id = call.pending.next_id();
    match call.downstream.submit(id, &inner, event, input, &context) {
        Ok(cancel) => {
            call.pending.insert(
                id,
                Persistent::save(ctx, resolve),
                Persistent::save(ctx, reject),
                cancel,
            );
            Ok(())
        }
        Err(error) => reject.call::<_, ()>((error,)),
    }
}

/// Drive a harness promise until it settles, running the job queue and
/// answering `next()` from the downstream runner between suspensions.
///
/// The worker never blocks inside a JavaScript call: an `await` returns to
/// this loop, which is the only place that waits, and it waits under the
/// call's deadline.
pub(super) fn drive_promise(
    ctx: &Ctx<'_>,
    promise: &rquickjs::Promise<'_>,
    deadline: &Deadline,
    downstream: &DownstreamPool,
    pending: &PendingInner,
    budget_message: &str,
) -> Result<String, String> {
    loop {
        // rquickjs 0.15 replaced the per-job `execute_pending_job` bool with
        // `drain_jobs`, which stops at the first failed job. Calling it again
        // continues with the rest of the queue, so looping on `Err` pumps the
        // way this loop did before: a failing job must not strand the queue,
        // and the promise check below is what decides the hook's fate.
        while ctx.drain_jobs().is_err() {}
        if let Some(result) = promise.result::<String>() {
            return result.map_err(|error| js_error(ctx, error));
        }
        if pending.is_empty() {
            return Err("the hook is waiting on a promise that nothing will settle".to_string());
        }

        let remaining = deadline.remaining().unwrap_or(Duration::ZERO);
        if remaining.is_zero() {
            deadline.expire();
            downstream.forget_runner();
            pending.reject_all(ctx, budget_message);
            continue;
        }

        if let Some(completion) = downstream.wait(remaining) {
            // A completion whose id is unknown belongs to a run that was
            // already abandoned at an earlier deadline.
            if let Some(entry) = pending.take(completion.id) {
                downstream.record_success();
                if let Ok(resolve) = entry.resolve.restore(ctx) {
                    let _ = resolve.call::<_, ()>((inner_result_json(&completion.result),));
                }
            }
        } else {
            deadline.expire();
            downstream.abandon_runner();
            pending.reject_all(ctx, budget_message);
        }
    }
}

/// Install the native `next()` endpoint and run the chain to completion.
pub(super) fn run_chain<'js>(
    ctx: &Ctx<'js>,
    chain: &str,
    context_json: &str,
    request: &Request,
    inner_call: &Rc<InnerCall>,
) -> Result<HookFireResult, String> {
    let captured = Rc::clone(inner_call);
    // The context arrives as a parameter instead of being captured: a `Ctx`
    // held by a closure stored inside the context is a reference cycle.
    let start = Function::new(
        ctx.clone(),
        move |start_ctx: Ctx<'js>,
              event: String,
              input: String,
              context_json: String,
              resolve: Function<'js>,
              reject: Function<'js>|
              -> rquickjs::Result<()> {
            start_inner(
                &start_ctx,
                &captured,
                &event,
                &input,
                &context_json,
                resolve,
                reject,
            )
        },
    )
    .map_err(|error| {
        format!(
            "could not install the downstream executor: {}",
            js_error(ctx, error)
        )
    })?;
    ctx.globals()
        .set("__codapeStartInner", start)
        .map_err(|error| {
            format!(
                "could not install the downstream executor: {}",
                js_error(ctx, error)
            )
        })?;

    let runner: Function<'js> = ctx.globals().get("__codapeRun").map_err(|error| {
        format!(
            "could not read the runtime harness: {}",
            js_error(ctx, error)
        )
    })?;
    let value: Value<'js> = runner
        .call((
            chain,
            request.event.clone(),
            request.input.clone(),
            context_json,
            is_gating_event(&request.event),
        ))
        .map_err(|error| {
            format!(
                "the hook chain could not be called: {}",
                js_error(ctx, error)
            )
        })?;
    let promise = value
        .into_promise()
        .ok_or_else(|| "the hook chain did not return a promise".to_string())?;
    let text = drive_promise(
        ctx,
        &promise,
        &inner_call.deadline,
        &inner_call.downstream,
        &inner_call.pending,
        &inner_call.budget_message,
    )?;
    parse_chain_result(&text)
}

/// Run the handler registered for one button id.
///
/// The outer `Result` is a harness/engine failure; the inner one is the
/// handler's own error message, which is not a failure of the worker.
pub(super) fn run_activation<'js>(
    ctx: &Ctx<'js>,
    id: &str,
    deadline: &Deadline,
    downstream: &DownstreamPool,
    budget_message: &str,
) -> Result<Result<codape_core::ui_protocol::ModUiActivation, String>, String> {
    let activate: Function<'js> = ctx.globals().get("__codapeActivate").map_err(|error| {
        format!(
            "could not read the runtime harness: {}",
            js_error(ctx, error)
        )
    })?;
    let event = serde_json::json!({ "id": id }).to_string();
    let value: Value<'js> = activate.call((id, event)).map_err(|error| {
        format!(
            "the activation handler could not be called: {}",
            js_error(ctx, error)
        )
    })?;
    let promise = value
        .into_promise()
        .ok_or_else(|| "the activation handler did not return a promise".to_string())?;
    let pending = PendingInner::default();
    let text = drive_promise(
        ctx,
        &promise,
        deadline,
        downstream,
        &pending,
        budget_message,
    )?;
    parse_activation_result(&text)
}

/// Read the harness chain's merged result back.
pub(super) fn parse_chain_result(text: &str) -> Result<HookFireResult, String> {
    let reply: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| format!("the hook chain returned unreadable output: {error}"))?;

    let ui = match reply.get("ui") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(value) => parse_ui_elements(value)
            .map_err(|error| format!("the hook chain returned invalid UI: {error}"))?,
    };
    let strings = |name: &str| {
        reply
            .get(name)
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };

    Ok(HookFireResult {
        stop: reply
            .get("stop")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        updated_input: string_field(&reply, "updatedInput"),
        updated_tool_output: string_field(&reply, "updatedToolOutput"),
        watch_paths: strings("watchPaths"),
        errors: strings("errors"),
        failed: reply
            .get("failed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        ui,
        pending_prompts: strings("pendingPrompts"),
        panel_updates: panels(&reply, "panelUpdates", "the hook chain")?,
    })
}

/// Read the panel updates out of a harness reply.
///
/// The per-call reply names them `panels`; the merged chain result names them
/// `panelUpdates`, matching the rest of the merged result's field naming. Both
/// decode the same array and both must reject a malformed one rather than
/// apply half of it.
pub(super) fn panels(
    reply: &serde_json::Value,
    key: &str,
    who: &str,
) -> Result<Vec<codape_core::ui_protocol::ModPanelUpdate>, String> {
    match reply.get(key) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(value) => codape_core::ui_protocol::parse_mod_panel_updates(value)
            .map_err(|error| format!("{who} returned invalid panels: {error}")),
    }
}

/// Read the harness activation result back.
pub(super) fn parse_activation_result(
    text: &str,
) -> Result<Result<codape_core::ui_protocol::ModUiActivation, String>, String> {
    let reply: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| format!("the activation handler returned unreadable output: {error}"))?;

    if reply.get("found").and_then(serde_json::Value::as_bool) == Some(false) {
        return Ok(Ok(codape_core::ui_protocol::ModUiActivation::default()));
    }
    if reply.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        return Ok(Err(string_field(&reply, "error")
            .unwrap_or_else(|| "the activation handler failed".to_string())));
    }
    let elements = match reply.get("ui") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(value) => parse_ui_elements(value)
            .map_err(|error| format!("the activation handler returned invalid UI: {error}"))?,
    };
    Ok(Ok(codape_core::ui_protocol::ModUiActivation {
        elements,
        panel_updates: panels(&reply, "panels", "the activation handler")?,
    }))
}

/// The wall-clock error text shared by the hook and activation paths.
pub(super) fn budget_error(limits: &ModLimits, what: &str) -> String {
    format!(
        "the {what} exceeded its {} ms wall-clock budget",
        limits.hook_timeout.as_millis()
    )
}

/// A result that reports `error` as a hook failure, fail-closed on a gate.
pub(super) fn failure_result(event: &str, error: String) -> HookFireResult {
    let mut result = HookFireResult {
        failed: true,
        errors: vec![error],
        ..HookFireResult::default()
    };
    if is_gating_event(event) {
        result.stop = true;
    }
    result
}

/// Merge a failure with the inner executor's result.
///
/// Both sides ran, so `stop` and `failed` are disjunctions. The inner executor
/// ran second and wins an `updated_*` conflict; a side that left the field
/// unset does not erase what the other set. Watch paths are combined and
/// deduplicated in first-seen order.
pub(super) fn merge_with_inner(js: HookFireResult, inner: HookFireResult) -> HookFireResult {
    let mut watch_paths = js.watch_paths;
    watch_paths.extend(inner.watch_paths);
    let mut errors = js.errors;
    errors.extend(inner.errors);
    let mut ui = js.ui;
    ui.extend(inner.ui);
    let mut pending_prompts = js.pending_prompts;
    pending_prompts.extend(inner.pending_prompts);

    HookFireResult {
        stop: js.stop || inner.stop,
        updated_input: inner.updated_input.or(js.updated_input),
        updated_tool_output: inner.updated_tool_output.or(js.updated_tool_output),
        errors,
        failed: js.failed || inner.failed,
        watch_paths: dedupe_paths(watch_paths),
        ui,
        pending_prompts,
        panel_updates: {
            let mut updates = js.panel_updates;
            updates.extend(inner.panel_updates);
            updates
        },
    }
}

pub(super) fn dedupe_paths(paths: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::with_capacity(paths.len());
    for path in paths {
        if seen.insert(path.clone()) {
            unique.push(path);
        }
    }
    unique
}

pub(super) fn string_field(value: &serde_json::Value, name: &str) -> Option<String> {
    value
        .get(name)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// Format a QuickJS error, reading the pending exception when there is one.
///
/// Taking the error by value keeps the common
/// `.map_err(|error| js_error(ctx, error))` call sites direct; the value is
/// only inspected.
#[allow(clippy::needless_pass_by_value)]
pub(super) fn js_error(ctx: &Ctx<'_>, error: rquickjs::Error) -> String {
    if matches!(error, rquickjs::Error::Exception) {
        let value = ctx.catch();
        if let Some(exception) = value.as_exception() {
            return exception
                .message()
                .unwrap_or_else(|| "JavaScript exception".to_string());
        }
        return value
            .into_string()
            .and_then(|text| text.to_string().ok())
            .unwrap_or_else(|| "JavaScript exception".to_string());
    }
    error.to_string()
}
