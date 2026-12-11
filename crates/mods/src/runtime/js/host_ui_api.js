'use strict';
(function () {
  const STYLES = ['plain', 'bold', 'dim', 'warning', 'error', 'notice'];
  // `$.session.notify` limits. The text is capped before it is staged; the
  // per-call cap keeps a loop from flooding the transcript. Further calls are
  // dropped, and one summary element reports how many were lost.
  const MAX_NOTICE_LENGTH = 2048;
  const MAX_NOTICES_PER_CALL = 16;
  // `$.session.submit` limits. The text is capped before it is staged; the
  // per-call cap keeps one hook from flooding the next turn. Further calls are
  // dropped, and one summary element reports how many were lost. The runtime
  // additionally caps what a whole turn may leave queued.
  const MAX_SUBMISSION_LENGTH = 8192;
  const MAX_SUBMISSIONS_PER_CALL = @@MAX_SUBMISSIONS_PER_CALL@@;
  const MAX_PANEL_UPDATES_PER_CALL = @@MAX_PANEL_SLOTS@@;
  const TRUNCATION_MARKER = '…';
  const staging = [];
  const notices = [];
  // One array per hook call. A hook that calls `next()` runs later hooks
  // synchronously inside its own call, so a nested call pushes a fresh frame
  // and restores the outer one on return; without that, the inner call's reset
  // would discard what the outer hook had already submitted.
  let submissions = [];
  const submissionFrames = [];
  let droppedNotices = 0;
  let droppedSubmissions = 0;
  // Panel changes a hook asked for. Unlike `staging`, these outlive the call:
  // the host applies them to a slot it keeps on screen, so they travel as
  // operations rather than as a whole new set of panels.
  // `let`, not `const`: the per-call frame swaps this array, exactly as
  // `submissions` does. A `const` here is a strict-mode TypeError on the first
  // nested call, and it takes the whole host API install down with it.
  let panelUpdates = [];
  let droppedPanels = 0;
  const panelFrames = [];

  function notify(text) {
    if (typeof text !== 'string') {
      throw new TypeError('$.session.notify(text): text must be a string');
    }
    if (text.length === 0) {
      throw new TypeError('$.session.notify(text): text must be a non-empty string');
    }
    if (notices.length >= MAX_NOTICES_PER_CALL) {
      droppedNotices += 1;
      return undefined;
    }
    const value = text.length > MAX_NOTICE_LENGTH
      ? text.slice(0, MAX_NOTICE_LENGTH) + TRUNCATION_MARKER
      : text;
    notices.push({ type: 'text', text: value, style: 'notice' });
    return undefined;
  }

  // Queue a user message for after the current turn. This never touches the
  // engine: it only stages text here. The turn loop drains it when idle and
  // submits it as an ordinary user turn, so it goes through the same
  // permission pipeline as anything a person types.
  function submit(text) {
    if (typeof text !== 'string') {
      throw new TypeError('$.session.submit(text): text must be a string');
    }
    if (text.length === 0) {
      throw new TypeError('$.session.submit(text): text must be a non-empty string');
    }
    if (submissions.length >= MAX_SUBMISSIONS_PER_CALL) {
      droppedSubmissions += 1;
      return undefined;
    }
    const value = text.length > MAX_SUBMISSION_LENGTH
      ? text.slice(0, MAX_SUBMISSION_LENGTH) + TRUNCATION_MARKER
      : text;
    submissions.push(value);
    return undefined;
  }

  function styleName(style) {
    if (style === undefined || style === null) return 'plain';
    if (typeof style !== 'string') {
      throw new TypeError('$.ui.text(text, style): style must be a string');
    }
    const normalized = style.toLowerCase();
    if (STYLES.indexOf(normalized) === -1) {
      throw new TypeError("$.ui.text(text, style): unknown style '" + style + "'; expected one of " + STYLES.join(', '));
    }
    return normalized;
  }

  function assertElement(element, depth) {
    if (depth > 32) {
      throw new RangeError('$.ui.render: UI elements may nest at most 32 levels');
    }
    if (element === null || typeof element !== 'object' || Array.isArray(element)) {
      throw new TypeError('$.ui.render: every element must be an object created by $.ui.text(), $.ui.box() or $.ui.button()');
    }
    if (element.type === 'text') {
      if (typeof element.text !== 'string') {
        throw new TypeError('$.ui.text(text, style): text must be a string');
      }
      styleName(element.style);
      return;
    }
    if (element.type === 'button') {
      if (typeof element.label !== 'string' || element.label.length === 0) {
        throw new TypeError('$.ui.button(label, id): label must be a non-empty string');
      }
      if (typeof element.id !== 'string' || element.id.length === 0) {
        throw new TypeError('$.ui.button(label, id): id must be a non-empty string');
      }
      return;
    }
    if (element.type === 'box') {
      if (element.title !== null && element.title !== undefined && typeof element.title !== 'string') {
        throw new TypeError('$.ui.box({title}, children...): title must be a string');
      }
      if (!Array.isArray(element.children)) {
        throw new TypeError('$.ui.box({title}, children...): children must be an array');
      }
      for (let index = 0; index < element.children.length; index++) {
        assertElement(element.children[index], depth + 1);
      }
      return;
    }
    throw new TypeError("$.ui.render: unknown element type '" + String(element.type) + "'");
  }

  const ui = {
    text: function (text, style) {
      if (typeof text !== 'string') {
        throw new TypeError('$.ui.text(text, style): text must be a string');
      }
      return { type: 'text', text: text, style: styleName(style) };
    },
    box: function (options) {
      let title = null;
      let start = 0;
      if (options !== undefined && options !== null) {
        if (typeof options !== 'object' || Array.isArray(options)) {
          throw new TypeError('$.ui.box({title}, children...): the first argument must be an options object');
        }
        if (options.title !== undefined && options.title !== null) {
          if (typeof options.title !== 'string') {
            throw new TypeError('$.ui.box({title}, children...): title must be a string');
          }
          title = options.title;
        }
        start = 1;
      }
      const children = [];
      for (let index = start; index < arguments.length; index++) {
        const child = arguments[index];
        if (Array.isArray(child)) {
          for (let inner = 0; inner < child.length; inner++) {
            assertElement(child[inner], 1);
            children.push(child[inner]);
          }
        } else {
          assertElement(child, 1);
          children.push(child);
        }
      }
      return { type: 'box', title: title, children: children };
    },
    button: function (label, id) {
      if (typeof label !== 'string' || label.length === 0) {
        throw new TypeError('$.ui.button(label, id): label must be a non-empty string');
      }
      if (typeof id !== 'string' || id.length === 0) {
        throw new TypeError('$.ui.button(label, id): id must be a non-empty string');
      }
      return { type: 'button', label: label, id: id };
    },
    onActivate: function (id, handler) {
      if (typeof id !== 'string' || id.length === 0) {
        throw new TypeError('$.ui.onActivate(id, handler): id must be a non-empty string');
      }
      if (typeof handler !== 'function') {
        throw new TypeError('$.ui.onActivate(id, handler): handler must be a function');
      }
      __codapeOnActivate(id, handler);
      return undefined;
    },
    render: function (element) {
      if (arguments.length === 0) {
        throw new TypeError('$.ui.render(element(s)): at least one element is required');
      }
      const elements = arguments.length > 1
        ? Array.prototype.slice.call(arguments)
        : (Array.isArray(element) ? element : [element]);
      for (let index = 0; index < elements.length; index++) {
        assertElement(elements[index], 0);
        staging.push(elements[index]);
      }
      return undefined;
    },
    // Draw a panel beside the conversation and keep it there. Unlike
    // `$.ui.render`, which appends a block to the transcript, this changes a
    // slot the host holds: the panel stays on screen after the hook call
    // returns, and calling `$.ui.panel(slot, ...)` again replaces it in place.
    // A panel is per session; nothing but `clearPanel` or the session ending
    // removes one.
    panel: function (slot) {
      if (typeof slot !== 'string' || slot.length === 0) {
        throw new TypeError('$.ui.panel(slot, elements...): slot must be a non-empty string');
      }
      if (arguments.length < 2) {
        throw new TypeError('$.ui.panel(slot, elements...): at least one element is required');
      }
      if (panelUpdates.length >= MAX_PANEL_UPDATES_PER_CALL) {
        droppedPanels += 1;
        return undefined;
      }
      const elements = [];
      for (let index = 1; index < arguments.length; index++) {
        const child = arguments[index];
        if (Array.isArray(child)) {
          for (let inner = 0; inner < child.length; inner++) {
            assertElement(child[inner], 0);
            elements.push(child[inner]);
          }
        } else {
          assertElement(child, 0);
          elements.push(child);
        }
      }
      panelUpdates.push({ op: 'set', slot: slot, elements: elements });
      return undefined;
    },
    // Remove a panel from the session. An unknown slot is a no-op rather than
    // an error: a mod that clears on the way out should not have to know
    // whether it ever drew.
    clearPanel: function (slot) {
      if (typeof slot !== 'string' || slot.length === 0) {
        throw new TypeError('$.ui.clearPanel(slot): slot must be a non-empty string');
      }
      if (panelUpdates.length >= MAX_PANEL_UPDATES_PER_CALL) {
        droppedPanels += 1;
        return undefined;
      }
      panelUpdates.push({ op: 'clear', slot: slot });
      return undefined;
    },
    // Host plumbing: the dispatcher clears and drains this area around each
    // hook call. Mods have no reason to call these.
    __resetUi: function () {
      staging.length = 0;
      notices.length = 0;
      droppedNotices = 0;
    },
    // Panel updates are taken per call and are not part of the staging area:
    // the dispatcher hands them back beside the elements. The frame mirrors
    // submissions, because a mod whose first hook calls `next()` runs its own
    // later hooks in this same realm while the first is still suspended.
    __takePanelUpdates: function () {
      const taken = { updates: panelUpdates, dropped: droppedPanels };
      const parent = panelFrames.pop();
      if (parent) {
        panelUpdates = parent.updates;
        droppedPanels = parent.dropped;
      } else {
        panelUpdates = [];
        droppedPanels = 0;
      }
      return taken;
    },
    // Start a hook call's submission frame. `__resetUi` deliberately leaves
    // submissions alone: a call nested by `next(e)` must not clear its parent.
    // Panel updates get the same treatment, for the same reason.
    __beginCall: function () {
      submissionFrames.push({ prompts: submissions, dropped: droppedSubmissions });
      submissions = [];
      droppedSubmissions = 0;
      panelFrames.push({ updates: panelUpdates, dropped: droppedPanels });
      panelUpdates = [];
      droppedPanels = 0;
    },
    // The dispatcher takes submissions separately from rendered elements: they
    // are not displayed, they are handed to the turn loop. Taking also closes
    // the frame and restores the caller's submissions.
    __takeSubmissions: function () {
      const taken = { prompts: submissions.slice(), dropped: droppedSubmissions };
      const parent = submissionFrames.pop();
      if (parent) {
        submissions = parent.prompts;
        droppedSubmissions = parent.dropped;
      } else {
        submissions = [];
        droppedSubmissions = 0;
      }
      return taken;
    },
    // Notices are prepended in emission order, so `$.session.notify` output
    // always appears before anything the same hook call staged with
    // `$.ui.render`.
    __takeUi: function () {
      const taken = notices.concat(staging);
      notices.length = 0;
      staging.length = 0;
      if (droppedNotices > 0) {
        const dropped = droppedNotices;
        droppedNotices = 0;
        taken.push({
          type: 'text',
          text: '[' + dropped + ' notification(s) dropped: at most '
            + MAX_NOTICES_PER_CALL + ' per hook call]',
          style: 'dim'
        });
      }
      return taken;
    }
  };

  Object.defineProperty($.session, 'notify', {
    value: notify,
    writable: false,
    enumerable: true,
    configurable: false
  });

  Object.defineProperty($.session, 'submit', {
    value: submit,
    writable: false,
    enumerable: true,
    configurable: false
  });

  Object.freeze(ui);
  $.ui = ui;
})();
Object.freeze($.session.surfaceCapabilities);
Object.freeze($.session);
Object.freeze($);
