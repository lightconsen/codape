'use strict';
globalThis.__codapeMods = [];
globalThis.__codapeActivations = [];

globalThis.__codapeNormalize = function (value) {
  if (value === undefined || value === null || typeof value !== 'object') return null;
  const normalized = {};
  if (value.stop === true) normalized.stop = true;
  const updatedInput = value.updatedInput !== undefined ? value.updatedInput : value.updated_input;
  if (typeof updatedInput === 'string') normalized.updatedInput = updatedInput;
  const updatedToolOutput = value.updatedToolOutput !== undefined ? value.updatedToolOutput : value.updated_tool_output;
  if (typeof updatedToolOutput === 'string') normalized.updatedToolOutput = updatedToolOutput;
  const watchPaths = value.watchPaths !== undefined ? value.watchPaths : value.watch_paths;
  if (Array.isArray(watchPaths)) {
    normalized.watchPaths = watchPaths.filter(function (path) { return typeof path === 'string'; });
  }
  return normalized;
};

globalThis.__codapeCall = async function (modIndex, hookIndex, event, input, contextJson, nextFn) {
  const module = __codapeMods[modIndex];
  const registration = module !== undefined ? module[hookIndex] : undefined;
  if (!registration) {
    return JSON.stringify({ ok: false, error: 'hook registration ' + modIndex + '/' + hookIndex + ' is missing' });
  }

  let eventObject = {};
  try {
    const parsed = JSON.parse(input);
    if (parsed !== null && typeof parsed === 'object' && !Array.isArray(parsed)) {
      eventObject = parsed;
    }
  } catch (_) {
    eventObject = {};
  }
  eventObject.event = event;
  eventObject.input = input;

  try {
    const parsedContext = JSON.parse(contextJson);
    if (parsedContext !== null && typeof parsedContext === 'object') {
      for (const key of Object.keys(parsedContext)) {
        if (key === 'tool_input') {
          try {
            eventObject[key] = JSON.parse(parsedContext[key]);
            continue;
          } catch (_) {
            // Not JSON; fall through and expose the raw string.
          }
        }
        eventObject[key] = parsedContext[key];
      }
    }
  } catch (_) {
    // A malformed context is simply not exposed.
  }

  const host = registration.host;
  // The surface a person is looking at, supplied by the host. A host that has
  // not configured one is the terminal, which is what Codape ships.
  eventObject.surface = (host && host.session && host.session.surface) || 'terminal';
  eventObject.surfaceCapabilities = (host && host.session && host.session.surfaceCapabilities)
    || { interactive: false, mouse: false, images: false };
  const ui = host && host.ui;
  if (ui && typeof ui.__resetUi === 'function') ui.__resetUi();
  if (ui && typeof ui.__beginCall === 'function') ui.__beginCall();

  try {
    // A hook may be `async` and may `await next(e)`. Awaiting here releases
    // the worker's JavaScript stack; the host drives the promise to
    // completion under the call's deadline.
    const value = await registration.hook(host, eventObject, nextFn);
    // Take whatever `$.ui.render` staged, even when the hook returns nothing:
    // rendering is itself the result. Submissions live beside the UI staging
    // area: they are not rendered, they cross the worker boundary as text for
    // the turn loop to drain. A call that went over the per-hook cap gets one
    // dim notice, as `notify` does for its own overflow.
    const staged = (ui && typeof ui.__takeUi === 'function') ? ui.__takeUi() : [];
    const submitted = (ui && typeof ui.__takeSubmissions === 'function')
      ? ui.__takeSubmissions()
      : { prompts: [], dropped: 0 };
    const panels = (ui && typeof ui.__takePanelUpdates === 'function')
      ? ui.__takePanelUpdates()
      : { updates: [], dropped: 0 };
    if (submitted.dropped > 0) {
      staged.push({
        type: 'text',
        text: '[' + submitted.dropped + ' mod submission(s) dropped: at most '
          + __codapeMaxSubmissionsPerCall + ' per hook call]',
        style: 'dim'
      });
    }
    if (panels.dropped > 0) {
      staged.push({
        type: 'text',
        text: '[' + panels.dropped + ' panel update(s) dropped: at most '
          + __codapeMaxPanelSlots + ' per hook call]',
        style: 'dim'
      });
    }
    return JSON.stringify({
      ok: true,
      result: __codapeNormalize(value),
      ui: staged,
      submissions: submitted.prompts,
      panels: panels.updates
    });
  } catch (error) {
    if (ui && typeof ui.__takeSubmissions === 'function') ui.__takeSubmissions();
    if (ui && typeof ui.__takeUi === 'function') ui.__takeUi();
    if (ui && typeof ui.__takePanelUpdates === 'function') ui.__takePanelUpdates();
    const message = (error && error.message) ? String(error.message) : String(error);
    return JSON.stringify({ ok: false, error: message });
  }
};

// A button activation looks up the last handler registered for the id across
// every mod (a later registration replaces an earlier one), calls it with its
// own realm's `$`, and returns whatever it staged plus whatever elements it
// returned. Validation of the returned tree happens at the Rust boundary.
globalThis.__codapeActivate = async function (id, eventJson) {
  let chosen = null;
  for (let modIndex = 0; modIndex < __codapeActivations.length; modIndex++) {
    const handlers = __codapeActivations[modIndex];
    for (let index = 0; index < handlers.length; index++) {
      if (handlers[index] !== null && handlers[index].id === id) chosen = handlers[index];
    }
  }
  if (chosen === null) {
    return JSON.stringify({ found: false, ok: true, ui: [] });
  }

  const host = chosen.host;
  const ui = host && host.ui;
  if (ui && typeof ui.__resetUi === 'function') ui.__resetUi();
  // An activation handler cannot submit a prompt, but it can call submit();
  // the frame exists so those calls are discarded rather than leaking into the
  // next hook call.
  if (ui && typeof ui.__beginCall === 'function') ui.__beginCall();

  try {
    let event = {};
    try {
      const parsed = JSON.parse(eventJson);
      if (parsed !== null && typeof parsed === 'object' && !Array.isArray(parsed)) {
        event = parsed;
      }
    } catch (_) {
      event = {};
    }
    event.event = 'ModUiActivate';
    event.input = id;
    event.id = id;
    event.surface = (host && host.session && host.session.surface) || 'terminal';
    event.surfaceCapabilities = (host && host.session && host.session.surfaceCapabilities)
      || { interactive: false, mouse: false, images: false };

    const value = await chosen.handler(host, event);
    const staged = (ui && typeof ui.__takeUi === 'function') ? ui.__takeUi() : [];
    // Close the submission frame; an activation cannot start a turn.
    if (ui && typeof ui.__takeSubmissions === 'function') ui.__takeSubmissions();
    // A button press is a mod deciding its panel should change, so this path
    // carries panel updates too. They leave through the same reply as a hook's,
    // and the host applies them to the same slots.
    const panels = (ui && typeof ui.__takePanelUpdates === 'function')
      ? ui.__takePanelUpdates()
      : { updates: [], dropped: 0 };
    let returned = [];
    if (Array.isArray(value)) {
      returned = value;
    } else if (value !== null && typeof value === 'object') {
      returned = [value];
    }
    return JSON.stringify({
      found: true,
      ok: true,
      ui: staged.concat(returned),
      panels: panels.updates
    });
  } catch (error) {
    if (ui && typeof ui.__takeSubmissions === 'function') ui.__takeSubmissions();
    if (ui && typeof ui.__takeUi === 'function') ui.__takeUi();
    const message = (error && error.message) ? String(error.message) : String(error);
    return JSON.stringify({ found: true, ok: false, error: message, ui: [] });
  }
};

// ── The chain ───────────────────────────────────────────────────────────────
//
// A merged result has exactly the shape of HookFireResult: `stop`,
// `updatedInput` and `updatedToolOutput` (string or null), `watchPaths`,
// `errors`, `failed`, and `ui`. `__codapeChain` runs `hooks[start..]` in
// order. If a hook calls `next`, that hook's closure recurses for the hooks
// after it, the recursion runs the inner executor when no deeper hook called
// `next`, and this level then merges the hook's own return value over that
// downstream result and stops: the remaining hooks already ran inside `next`.
// If no hook at this level calls `next`, the loop runs them all and then the
// inner executor once.

globalThis.__codapeEmptyResult = function () {
  return {
    stop: false,
    updatedInput: null,
    updatedToolOutput: null,
    watchPaths: [],
    errors: [],
    failed: false,
    ui: [],
    pendingPrompts: [],
    panelUpdates: []
  };
};

// Submissions merge in call order. Identical adjacent messages are folded:
// two hooks that independently queue the same text should submit it once.
globalThis.__codapeDedupePrompts = function (prompts) {
  const unique = [];
  for (let index = 0; index < prompts.length; index++) {
    if (unique.length === 0 || unique[unique.length - 1] !== prompts[index]) {
      unique.push(prompts[index]);
    }
  }
  return unique;
};

globalThis.__codapeDedupe = function (paths) {
  // A null prototype keeps a path such as "__proto__" an ordinary entry.
  const seen = Object.create(null);
  const unique = [];
  for (let index = 0; index < paths.length; index++) {
    const path = paths[index];
    if (seen[path] !== true) {
      seen[path] = true;
      unique.push(path);
    }
  }
  return unique;
};

// What `next(e)` hands back to the hook: the public result, without the UI
// snapshot, and detached from the stored downstream result so a hook that
// mutates it cannot change what is merged.
globalThis.__codapePublicResult = function (result) {
  return {
    stop: result.stop,
    updatedInput: result.updatedInput,
    updatedToolOutput: result.updatedToolOutput,
    watchPaths: result.watchPaths.slice(),
    errors: result.errors.slice(),
    failed: result.failed
  };
};

// The calling hook's non-null fields win; `stop` is OR-ed; watch paths are
// combined and deduplicated; downstream errors and failure state are carried.
// The calling hook's submissions happened before it called `next`, so they
// precede everything the downstream chain queued.
globalThis.__codapeMergeEffect = function (effect, ui, submissions, panels, downstream) {
  const ownWatchPaths = (effect !== null && Array.isArray(effect.watchPaths))
    ? effect.watchPaths
    : [];
  return {
    stop: (effect !== null && effect.stop === true) || downstream.stop,
    updatedInput: (effect !== null && effect.updatedInput !== undefined)
      ? effect.updatedInput
      : downstream.updatedInput,
    updatedToolOutput: (effect !== null && effect.updatedToolOutput !== undefined)
      ? effect.updatedToolOutput
      : downstream.updatedToolOutput,
    errors: downstream.errors.slice(),
    failed: downstream.failed,
    watchPaths: __codapeDedupe(ownWatchPaths.concat(downstream.watchPaths)),
    ui: ui.concat(downstream.ui),
    pendingPrompts: submissions.concat(downstream.pendingPrompts),
    panelUpdates: panels.concat(downstream.panelUpdates)
  };
};

globalThis.__codapeApplyEffect = function (combined, effect, ui, submissions, panels) {
  if (effect !== null) {
    if (effect.stop === true) combined.stop = true;
    if (effect.updatedInput !== undefined) combined.updatedInput = effect.updatedInput;
    if (effect.updatedToolOutput !== undefined) combined.updatedToolOutput = effect.updatedToolOutput;
    if (Array.isArray(effect.watchPaths)) combined.watchPaths = combined.watchPaths.concat(effect.watchPaths);
  }
  combined.ui = combined.ui.concat(ui);
  combined.pendingPrompts = combined.pendingPrompts.concat(submissions);
  combined.panelUpdates = combined.panelUpdates.concat(panels);
};

globalThis.__codapeApplyResult = function (combined, result) {
  combined.stop = combined.stop || result.stop;
  if (result.updatedInput !== null && result.updatedInput !== undefined) {
    combined.updatedInput = result.updatedInput;
  }
  if (result.updatedToolOutput !== null && result.updatedToolOutput !== undefined) {
    combined.updatedToolOutput = result.updatedToolOutput;
  }
  combined.watchPaths = combined.watchPaths.concat(result.watchPaths);
  combined.failed = combined.failed || result.failed;
  combined.errors = combined.errors.concat(result.errors);
  combined.ui = combined.ui.concat(result.ui);
  combined.pendingPrompts = combined.pendingPrompts.concat(result.pendingPrompts);
  combined.panelUpdates = combined.panelUpdates.concat(result.panelUpdates);
};

// The inner executor ran second, so it wins an updated-value conflict; a side
// that left a field unset does not erase what the other set.
globalThis.__codapeMergeWithInner = function (js, inner) {
  return {
    stop: js.stop || inner.stop,
    updatedInput: (inner.updatedInput !== null && inner.updatedInput !== undefined)
      ? inner.updatedInput
      : js.updatedInput,
    updatedToolOutput: (inner.updatedToolOutput !== null && inner.updatedToolOutput !== undefined)
      ? inner.updatedToolOutput
      : js.updatedToolOutput,
    errors: js.errors.concat(inner.errors),
    failed: js.failed || inner.failed,
    watchPaths: __codapeDedupe(js.watchPaths.concat(inner.watchPaths)),
    ui: js.ui.concat(inner.ui),
    pendingPrompts: js.pendingPrompts.concat(inner.pendingPrompts),
    panelUpdates: js.panelUpdates.concat(inner.panelUpdates)
  };
};

// `next(e)` returns a promise: the downstream chain ends in the host's
// configured hooks, which are asynchronous and must not block the thread that
// owns QuickJS. A hook that does not await `next()` still works — the level
// awaits the pending chain after the hook returns before merging.
globalThis.__codapeInner = function (event, input, contextJson) {
  return new Promise(function (resolve, reject) {
    __codapeStartInner(event, input, contextJson, resolve, reject);
  });
};

globalThis.__codapeChain = async function (hooks, start, event, input, contextJson, depth, gating) {
  const combined = __codapeEmptyResult();
  let nextCalled = false;

  for (let index = start; index < hooks.length; index++) {
    const hook = hooks[index];
    let downstream = null;
    let pendingDownstream = null;
    let used = false;
    let closed = false;

    const next = function (argument) {
      if (used || closed) {
        throw new TypeError('next(e) may only be called once per hook invocation');
      }
      used = true;
      if (depth + 1 > __codapeMaxChainDepth) {
        throw new RangeError('next(e) exceeded the chain depth limit of ' + __codapeMaxChainDepth);
      }

      let nextInput = input;
      let nextContext = contextJson;
      if (typeof argument === 'string') {
        nextInput = argument;
      } else if (argument !== null && typeof argument === 'object' && !Array.isArray(argument)) {
        if (typeof argument.input === 'string') {
          nextInput = argument.input;
        }
        if (argument.context !== null && typeof argument.context === 'object' && !Array.isArray(argument.context)) {
          const forwarded = {};
          for (const key of Object.keys(argument.context)) {
            if (typeof argument.context[key] === 'string') {
              forwarded[key] = argument.context[key];
            }
          }
          nextContext = JSON.stringify(forwarded);
        }
      }

      pendingDownstream = __codapeChain(hooks, index + 1, event, nextInput, nextContext, depth + 1, gating);
      return pendingDownstream.then(function (result) {
        downstream = result;
        return __codapePublicResult(result);
      });
    };

    const reply = JSON.parse(await __codapeCall(hook.m, hook.h, event, input, contextJson, next));
    closed = true;
    if (downstream === null && pendingDownstream !== null) {
      downstream = await pendingDownstream;
    }

    if (reply.ok) {
      const submissions = Array.isArray(reply.submissions) ? reply.submissions : [];
      const panels = Array.isArray(reply.panels) ? reply.panels : [];
      if (downstream !== null) {
        __codapeApplyResult(
          combined,
          __codapeMergeEffect(reply.result, reply.ui, submissions, panels, downstream)
        );
      } else {
        __codapeApplyEffect(combined, reply.result, reply.ui, submissions, panels);
      }
    } else {
      if (downstream !== null) {
        __codapeApplyResult(combined, downstream);
      }
      combined.failed = true;
      combined.errors.push('mod `' + hook.name + '`: ' + reply.error);
    }

    if (downstream !== null) {
      nextCalled = true;
      break;
    }
  }

  // A failed hook on a gating event fails closed, and the gate is closed
  // before the inner executor is reached, exactly as it was before the chain
  // became recursive.
  if (combined.failed && gating) combined.stop = true;

  let result = combined;
  if (!nextCalled && !combined.stop) {
    // The inner executor sees the input the JavaScript hooks settled on, as it
    // did before the chain existed.
    const innerInput = (combined.updatedInput !== null && combined.updatedInput !== undefined)
      ? combined.updatedInput
      : input;
    result = __codapeMergeWithInner(
      combined,
      JSON.parse(await __codapeInner(event, innerInput, contextJson))
    );
  }
  result.watchPaths = __codapeDedupe(result.watchPaths);
  result.pendingPrompts = __codapeDedupePrompts(result.pendingPrompts);
  // Only the outermost call finalizes: a deeper level would otherwise add the
  // same drop notice again after the outer level merges it back in.
  if (depth === 0 && result.pendingPrompts.length > __codapeMaxPendingPrompts) {
    const dropped = result.pendingPrompts.length - __codapeMaxPendingPrompts;
    result.pendingPrompts = result.pendingPrompts.slice(0, __codapeMaxPendingPrompts);
    result.ui.push({
      type: 'text',
      text: '[' + dropped + ' mod submission(s) dropped: at most '
        + __codapeMaxPendingPrompts + ' queued messages per hook firing]',
      style: 'dim'
    });
  }
  return result;
};

globalThis.__codapeRun = async function (chainJson, event, input, contextJson, gating) {
  return JSON.stringify(
    await __codapeChain(JSON.parse(chainJson), 0, event, input, contextJson, 0, gating === true)
  );
};

globalThis.__codapeMaxChainDepth = @@MAX_CHAIN_DEPTH@@;
globalThis.__codapeMaxSubmissionsPerCall = @@MAX_SUBMISSIONS_PER_CALL@@;
globalThis.__codapeMaxPanelSlots = @@MAX_PANEL_SLOTS@@;
globalThis.__codapeMaxPendingPrompts = @@MAX_PENDING_PROMPTS@@;
