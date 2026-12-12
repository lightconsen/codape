//! Submitting a turn: the one method that takes a prompt and drives it to a
//! terminal reason, in both the interactive and headless shapes.
//!
//! Ninth slice of the `impl ReplLoop` split, and the largest single method in
//! the block.

use super::SessionHost;
use super::{
    ConfirmationBus, ConfirmationRequest, ElicitationIds, EngineEvent, HashMap, HeadlessTurnGuard,
    PermissionSessionApprovals, QueryEngine, ReplLoop, Result, TerminalReason, append_mod_ui_block,
    attach_timing_to_frame, attach_usage_to_frame, permission_request_args, prompts,
    protocol_frame, spawn_headless_control_reader, unfinished_result_frame, wait_for_sigterm,
    write_interrupted_result,
};
use codape_core::elicitation::BusElicitationHandler;
use codape_core::elicitation_bus::ElicitationBus;

/// The permission control channel's moving parts, built together so the turn
/// method stays within its line budget. `bus` is `None` when the host did not
/// ask for the protocol; the forwarder then never runs.
struct PermissionChannel {
    bus: Option<ConfirmationBus>,
    approvals: PermissionSessionApprovals,
    rx: tokio::sync::mpsc::UnboundedReceiver<ConfirmationRequest>,
    forwarder: Option<tokio::task::JoinHandle<()>>,
}

fn spawn_permission_channel(host: &mut SessionHost, enabled: bool) -> PermissionChannel {
    let bus = if enabled {
        let bus = ConfirmationBus::new(16);
        host.permissions.confirmation_bus = Some(bus.clone());
        Some(bus)
    } else {
        None
    };
    let approvals: PermissionSessionApprovals =
        std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ConfirmationRequest>();
    let forwarder = bus.as_ref().map(|bus| {
        let bus = bus.clone();
        tokio::spawn(async move {
            while let Some(request) = bus.next_request().await {
                if tx.send(request).is_err() {
                    break;
                }
            }
        })
    });
    PermissionChannel {
        bus,
        approvals,
        rx,
        forwarder,
    }
}

/// The elicitation control channel's moving parts, spawned together so the
/// turn method stays within its line budget. `bus` is `None` when the host did
/// not ask for the protocol; the forwarder then never runs.
struct ElicitationChannel {
    bus: Option<ElicitationBus>,
    ids: ElicitationIds,
    rx: tokio::sync::mpsc::UnboundedReceiver<codape_core::elicitation_bus::ElicitationRequest>,
    forwarder: Option<tokio::task::JoinHandle<()>>,
}

/// The mod UI activation channel: button ids the host pressed, inbound on
/// stdin and consumed by the turn loop, which is where the sink is.
///
/// The activation itself runs blocking (the mod worker answers on a sync
/// channel with a reply budget), so the loop calls it through
/// `spawn_blocking`; the tree it returns is framed back out as the same
/// `mod_ui`/`mod_panel` frames a hook fire produces, not as a reply to the
/// press — a mod's button has no request id behind it.
struct ModActionChannel {
    handle: Option<codape_mods::ModUiHandle>,
    tx: tokio::sync::mpsc::UnboundedSender<String>,
    rx: tokio::sync::mpsc::UnboundedReceiver<String>,
}

impl ModActionChannel {
    /// Off unless the run reads stdin for control frames *and* a mod runtime
    /// with a UI handle is installed; the two halves of the `mod_ui`
    /// capability, which is exactly what the handshake promises together.
    fn new(enabled: bool, handle: Option<codape_mods::ModUiHandle>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            handle: enabled.then_some(()).and(handle),
            tx,
            rx,
        }
    }

    /// The sender the stdin reader forwards presses to, when there is a handle
    /// behind them.
    fn sender(&self) -> Option<tokio::sync::mpsc::UnboundedSender<String>> {
        self.handle.clone().map(|_| self.tx.clone())
    }
}

fn spawn_elicitation_channel(enabled: bool) -> ElicitationChannel {
    let bus = if enabled {
        Some(ElicitationBus::new(4))
    } else {
        None
    };
    let ids: ElicitationIds =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let (tx, rx) =
        tokio::sync::mpsc::unbounded_channel::<codape_core::elicitation_bus::ElicitationRequest>();
    let forwarder = bus.as_ref().map(|bus| {
        let bus = bus.clone();
        tokio::spawn(async move {
            while let Some(request) = bus.next_request().await {
                if tx.send(request).is_err() {
                    break;
                }
            }
        })
    });
    ElicitationChannel {
        bus,
        ids,
        rx,
        forwarder,
    }
}

impl ReplLoop {
    /// Write what a mod's activation drew, back onto the protocol stream.
    ///
    /// These are the same `mod_ui` and `mod_panel` system frames a hook fire
    /// produces, so a host has one path for "a mod drew something" no matter
    /// what caused it. Nothing is echoed for an activation that drew nothing:
    /// an id with no handler is ignored by the runtime by contract, and a
    /// host that pressed a live button gets the new tree. A *failed*
    /// activation does get a frame — the breaker tripping or the worker
    /// running out of its budget is the host's problem to know about, not
    /// something to discover by waiting for a repaint that will not come.
    fn emit_mod_activation(
        &self,
        protocol: &mut Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>>,
        session_id: &str,
        activation: Result<codape_core::ui_protocol::ModUiActivation, String>,
    ) {
        let verbose = self.host.options.verbose_tool_input;
        let events = match activation {
            Ok(activation) => {
                let mut events = Vec::new();
                if !activation.elements.is_empty() {
                    events.push(codape_core::types::EngineEvent::ModUi(activation.elements));
                }
                if !activation.panel_updates.is_empty() {
                    events.push(codape_core::types::EngineEvent::ModPanel(
                        activation.panel_updates,
                    ));
                }
                events
            }
            Err(error) => {
                tracing::warn!("a mod did not answer the button press: {error}");
                vec![codape_core::types::EngineEvent::Notification {
                    message: format!("the mod did not answer that button: {error}"),
                }]
            }
        };
        for event in events {
            let Some(frame) = protocol_frame(&event, session_id, verbose) else {
                continue;
            };
            let Some(sink) = protocol.as_mut() else {
                continue;
            };
            if let Err(error) = sink.emit(&frame) {
                tracing::warn!("could not write a mod UI update: {error}");
            }
        }
    }

    pub(super) async fn submit_prompt(&mut self, prompt: &str, headless_mode: bool) -> String {
        let (elicit_tx, mut elicit_rx) =
            tokio::sync::mpsc::channel::<codape_tools::ElicitRequest>(4);

        if let Some(ref dispatcher) = self.host.agents.dispatcher {
            dispatcher.set_elicit_tx(Some(elicit_tx));
        }

        // The protocol stream, if this run was asked for one. Taken out of
        // `self` before the pre-turn drain so a mod's SessionStart UI (and any
        // other event emitted before the turn) is still framed for the host.
        let mut protocol = self.host.protocol_sink.take();
        let session_id = self.host.current_session_id().unwrap_or_default();
        if let Some(sink) = self.host.protocol_sink.as_mut() {
            sink.note_session(&session_id);
        }

        let mut output = String::new();
        self.drain_events_with_sink(&mut output, &mut protocol, &session_id);

        // The headless control channel, when the host asked for one and can
        // answer: the engine's `Ask` becomes a `control_request` on the
        // protocol sink and the host's answer comes back on stdin. When it is
        // off the engine keeps its existing headless behaviour (the tool does
        // not run), so nothing changes for callers that opted out.
        //
        // A host that never answers leaves the turn waiting on the bus. That
        // is deliberate: a timeout would turn a slow person into a silent
        // denial. Turn shutdown and process exit drop the pending responders
        // with the bus.
        let perm_enabled = self.host.permissions.headless_control && protocol.is_some();
        let PermissionChannel {
            bus: permission_bus,
            approvals: permission_approvals,
            rx: mut permission_rx,
            forwarder: mut permission_forwarder,
        } = spawn_permission_channel(&mut self.host, perm_enabled);
        // The elicitation control channel mirrors the permission one: the
        // engine's elicitation handler puts questions on this bus, a forwarder
        // frames them as `control_request` elicitation, and the shared stdin
        // reader routes the answer back. Only wired when the host asked for the
        // protocol and can answer.
        let ElicitationChannel {
            bus: elicitation_bus,
            ids: elicitation_ids,
            rx: mut elicitation_rx,
            forwarder: mut elicitation_forwarder,
        } = spawn_elicitation_channel(self.host.permissions.headless_control && protocol.is_some());
        // Mod UI presses ride the same stdin reader as approvals and answers.
        // The handle was installed by the config load, before the handshake
        // advertised the capability, so what the host was promised here is what
        // this turn can actually do.
        let mut mod_actions = ModActionChannel::new(perm_enabled, self.mod_ui.ui_handle.clone());
        let mod_ui_handle = mod_actions.handle.clone();
        let mut permission_reader = permission_bus.as_ref().map(|bus| {
            let elicitation = elicitation_bus
                .as_ref()
                .map(|b| (b.clone(), std::sync::Arc::clone(&elicitation_ids)));
            spawn_headless_control_reader(
                bus.clone(),
                std::sync::Arc::clone(&permission_approvals),
                elicitation,
                mod_actions.sender(),
            )
        });

        let turn_started = std::time::Instant::now();
        // Watched in the loop rather than drained at the end, so the host sees
        // the turn as it happens instead of all at once when it is over.
        let mut live_events = self.host.session.event_rx.take();

        let mut options = self.host.build_submit_options();
        // The heuristic is off by default (the TUI handler writes stderr);
        // with the bus handler the question is a `control_request` instead.
        options.handle_elicitation = elicitation_bus.is_some();
        let mut engine = self.host.session.engine.take().unwrap();
        // Where this turn starts counting. `current_turn` is cumulative across
        // the session, so the turns this call consumed is the difference after
        // it returns. Every closing frame below used to report a hardcoded 1,
        // which is wrong for any run long enough to use tools: a benchmark
        // trial that made 30 model calls reported `num_turns: 1`, and
        // `--max-turns` is enforced against the same counter.
        //
        // The handle is taken before the engine crosses into its task: from
        // there on `engine` is owned by that task and the REPL cannot ask it
        // anything, including when a SIGTERM cuts the turn short. The two
        // frames for a turn that never finished are built from this handle
        // rather than from a number, so that neither can report a literal.
        let turn_counter = engine.turn_counter();
        let turns_before = turn_counter.value();
        // Where the spend is, captured before the engine crosses into its
        // task. `submit_streaming` takes `&mut self`, so the engine owns its
        // tracker for the whole turn and the REPL cannot borrow it back — but
        // the tracker itself is shared, so this handle keeps reading the same
        // numbers the turn is writing. Without it the closing frame a SIGTERM
        // writes reported zero tokens and zero milliseconds for a turn that
        // had run for half an hour.
        let cost_tracker = engine.cost_tracker().clone();
        // Reapply the session's fallback model: the engine crosses the task
        // boundary below, and an agent selection or `/model` may have rebuilt
        // the engine's model after `configure_repl` ran.
        engine.set_fallback_model(self.host.model.fallback_model.clone());
        // Installed before the turn task starts so an `Ask` on the very first
        // tool call sees the bus.
        if let Some(bus) = permission_bus.as_ref() {
            engine.set_confirmation_bus(bus.clone());
        }
        if let Some(bus) = elicitation_bus.as_ref() {
            engine.set_elicitation_handler(Box::new(BusElicitationHandler::new(bus.clone())));
        }
        let prompt_owned = prompt.to_string();
        // A `--print` turn owns its one closing frame. The process-wide SIGTERM
        // handler exits immediately, which skips that frame: the stream stops
        // on whatever event was last written, and a supervisor reading it
        // cannot tell "killed at its deadline" from "crashed". The guard makes
        // that handler step aside for the duration of this turn, and the
        // branch in the loop below writes `interrupted` before exiting.
        //
        // `play-zork` in the twelfth terminal-bench batch and `polyglot-rust-c`
        // in the ninth are the same shape: the last line of the stream is a
        // tool result, `codape-exit-code` is 124 from the harness's `timeout`,
        // and the outcome has to be inferred from timestamps.
        #[cfg(unix)]
        let mut sigterm = {
            use tokio::signal::unix::{SignalKind, signal};
            signal(SignalKind::terminate()).ok()
        };
        // No SIGTERM to catch on other platforms. The placeholder keeps
        // `closing_sink_owned` below compiling, and `wait_for_sigterm`'s
        // other platform body never resolves, so the branch stays off.
        #[cfg(not(unix))]
        let mut sigterm: Option<()> = None;
        let closing_sink_owned = headless_mode && protocol.is_some() && sigterm.is_some();
        let _headless_turn_guard = if closing_sink_owned {
            Some(HeadlessTurnGuard::enter())
        } else {
            None
        };
        let cwd_for_signal = self.host.cwd.clone();

        // A channel rather than a one-shot: the wait for it happens inside
        // `select!`, and a one-shot receiver is consumed by its own future —
        // so a poll that loses to another branch drops the receiver and
        // cancels the handoff, leaving the engine stranded. `recv()` on a
        // channel borrows instead, so losing a poll costs nothing.
        let (engine_tx, mut engine_rx) =
            tokio::sync::mpsc::channel::<(QueryEngine, Result<TerminalReason, String>)>(1);
        tokio::spawn(async move {
            let result = engine.submit_streaming(prompt_owned, options).await;
            let _ = engine_tx.send((engine, result)).await;
        });
        let (mut engine, result) = loop {
            tokio::select! {
            // External stop. This has to be a branch of the turn loop, not a
            // detached handler: only here is the protocol sink in hand, and
            // the closing frame is the whole point of catching the signal.
            () = async { wait_for_sigterm(&mut sigterm).await; },
            if closing_sink_owned => {
                let message = "SIGTERM ended the run before the turn finished";
                tracing::info!("Received SIGTERM mid-turn — writing an interrupted result");
                write_interrupted_result(
                    &mut protocol,
                    &session_id,
                    turn_started.elapsed(),
                    &turn_counter,
                    turns_before,
                    Some(&cost_tracker),
                    message,
                );
                if let Some(handle) = permission_forwarder.take() {
                    handle.abort();
                }
                if let Some(handle) = permission_reader.take() {
                    handle.abort();
                }
                let _ = crate::daemon::remove_pid_file();
                let _ = codape_session::recovery::remove(&cwd_for_signal);
                codape_session::plugin_monitors::terminate_all_monitors();
                std::process::exit(128 + 15);
            }
            Some(event) = async {
                match live_events.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if live_events.is_some() => {
                if let Some(sink) = protocol.as_mut()
                    && let Some(frame) = protocol_frame(&event, &session_id, self.host.options.verbose_tool_input)
                        && let Err(error) = sink.emit(&frame) {
                            tracing::warn!("could not write a protocol frame: {error}");
                        }
                if let EngineEvent::TextDelta(delta) = &event {
                    output.push_str(delta);
                }
                if let EngineEvent::ModUi(elements) = &event {
                    append_mod_ui_block(&mut output, elements);
                }
            }
            Some(request) = elicit_rx.recv() => {
                for (i, q) in request.questions.iter().enumerate() {
                    if let Some(text) = q.get("question").and_then(|v| v.as_str()) {
                        // Server-provided text reaches a raw terminal here:
                        // unfiltered, an ESC/OSC sequence could write the
                        // clipboard, retitle the window, or forge a prompt.
                        println!("  [{}] {}", i + 1, crate::orchestrator::sanitize_for_terminal(text));
                    }
                    if let Some(options) = q.get("options").and_then(|v| v.as_array()) {
                        for opt in options {
                            if let (Some(label), Some(desc)) = (
                                opt.get("label").and_then(|v| v.as_str()),
                                opt.get("description").and_then(|v| v.as_str()),
                            ) {
                                println!(
                                    "     {} — {}",
                                    crate::orchestrator::sanitize_for_terminal(label),
                                    crate::orchestrator::sanitize_for_terminal(desc)
                                );
                            }
                        }
                    }
                }
                print!("Your answer: ");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
                let answer = line.trim();
                let answers = serde_json::json!({ "answer": answer });
                let _ = request.response_tx.send(answers);
            }
            Some(request) = permission_rx.recv(), if permission_forwarder.is_some() => {
                // Record whether a session-wide answer is allowed before the
                // frame reaches the host, so an immediate reply cannot race
                // the mapping.
                if let Ok(mut approvals) = permission_approvals.lock() {
                    approvals.insert(request.id.clone(), request.allow_session);
                }
                if let Some(sink) = protocol.as_mut() {
                    let frame = codape_events::protocol::ControlRequestFrame::can_use_tool(
                        request.id.clone(),
                        request.tool_name.clone(),
                        permission_request_args(&request.arguments),
                        request.reason.clone(),
                        request.allow_session,
                    );
                    if let Err(error) =
                        sink.emit(&codape_events::ProtocolMessage::ControlRequest(frame))
                    {
                        tracing::warn!("could not write a control request: {error}");
                    }
                }
            }
            Some(request) = elicitation_rx.recv(), if elicitation_forwarder.is_some() => {
                // Record the id so the shared stdin reader routes the answer to
                // the elicitation bus rather than the confirmation bus.
                if let Ok(mut ids) = elicitation_ids.lock() {
                    ids.insert(request.id.clone());
                }
                if let Some(sink) = protocol.as_mut() {
                    let questions = request
                        .questions
                        .iter()
                        .map(|q| codape_events::protocol::ElicitationQuestion {
                            question: q.question.clone(),
                            header: q.header.clone(),
                            options: q
                                .options
                                .iter()
                                .map(|o| codape_events::protocol::ElicitationOption {
                                    label: o.label.clone(),
                                    description: o.description.clone(),
                                })
                                .collect(),
                            multi_select: q.multi_select,
                        })
                        .collect();
                    let frame = codape_events::protocol::ControlRequestFrame::elicitation(
                        request.id.clone(),
                        questions,
                    );
                    if let Err(error) =
                        sink.emit(&codape_events::ProtocolMessage::ControlRequest(frame))
                    {
                        tracing::warn!("could not write an elicitation request: {error}");
                    }
                }
            }
            Some(pressed) = mod_actions.rx.recv() => {
                // A press reaches here only while this loop runs, which is
                // while a turn runs: between turns nothing reads stdin, and a
                // host that presses after the final `result` is racing the
                // process exiting.
                let Some(handle) = mod_ui_handle.clone() else {
                    continue;
                };
                // Blocking by construction: the mod worker answers on a sync
                // channel within a reply budget, which is why the terminal runs
                // it off its own loop too.
                let activation = tokio::task::spawn_blocking(move || handle.activate(&pressed))
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                self.emit_mod_activation(&mut protocol, &session_id, activation);
            }
            received = engine_rx.recv() => {
                let Some(handoff) = received else {
                    // The task is gone and took the engine with it. Say so
                    // rather than waiting for a handoff that cannot come.
                    if let Some(handle) = permission_forwarder.take() {
                        handle.abort();
                    }
                    if let Some(handle) = permission_reader.take() {
                        handle.abort();
                    }
                    if let Some(handle) = elicitation_forwarder.take() {
                        handle.abort();
                    }
                    if let Some(bus) = elicitation_bus.as_ref() {
                        bus.abandon_all().await;
                    }
                    if permission_bus.is_some() {
                        self.host.permissions.confirmation_bus = None;
                    }
                    // The turn never reached its normal closing path; a
                    // stream-json consumer still needs exactly one
                    // `result`, and the sink has to survive for the next
                    // turn instead of being dropped with this task.
                    //
                    // Reporting `1` here was the same defect the SIGTERM
                    // branch had: a turn that panicked on its thirtieth model
                    // call told the host it made one, and carried no cost at
                    // all. The counter and the tracker both outlive the task,
                    // so both are readable here even though the engine is not.
                    let message = "the query task ended without returning its engine";
                    if let Some(mut sink) = protocol.take() {
                        let turn = sink.begin_turn(session_id.clone());
                        let frame = unfinished_result_frame(
                            &session_id,
                            codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
                            turn_started.elapsed(),
                            &turn_counter,
                            turns_before,
                            Some(&cost_tracker),
                            message,
                        );
                        if let Err(error) = turn.emit_turn_complete(frame) {
                            tracing::warn!("could not close the protocol turn: {error}");
                        }
                        self.host.protocol_sink = Some(sink);
                    }
                    return message.to_string();
                };
                break handoff;
            }            }
        };

        // The turn is over: no further request can arrive, and a reader left
        // blocked on stdin would outlive the turn.
        if let Some(handle) = permission_forwarder.take() {
            handle.abort();
        }
        if let Some(handle) = permission_reader.take() {
            handle.abort();
        }
        if let Some(handle) = elicitation_forwarder.take() {
            handle.abort();
        }
        if let Some(bus) = elicitation_bus.as_ref() {
            bus.abandon_all().await;
        }
        // The bus belonged to this turn. Leave it installed and a later turn
        // without the control channel would ask a host that is no longer
        // listening and wait forever.
        if permission_bus.is_some() {
            engine.clear_confirmation_bus();
            self.host.permissions.confirmation_bus = None;
        }

        self.host.session.engine = Some(engine);
        self.host.session.event_rx = live_events;

        self.host.record_turn_telemetry(&result);
        // The headless driver reads this after the turn: a stall terminal is
        // its cue to send the run back once, the artifact continuation's
        // sibling.
        self.host.last_terminal = result.as_ref().ok().cloned();
        if headless_mode {
            // Persist per turn, not only when the run ends, so a long
            // headless session is resumable even if the process is stopped.
            self.host.persist_headless_session();
        }
        // With the sink, not without it: the engine task hands the engine back
        // the moment it finishes, and events it sent just before that are
        // still in the channel. Draining them here without the sink appended
        // their text to the answer but emitted no frame for it, so a
        // stream-json host could see a `result` carrying the whole answer and
        // no `assistant`/`stream_event` frame at all — intermittently,
        // depending on whether the pump had already read them.
        self.drain_events_with_sink(&mut output, &mut protocol, &session_id);

        // One result frame closes the turn: `emit_turn_complete` consumes the
        // turn guard, so a turn cannot report itself finished twice.
        if let Some(mut sink) = protocol {
            let turn = sink.begin_turn(session_id.clone());
            let turns_used = turn_counter.consumed_since(turns_before);
            let mut frame = match &result {
                Ok(TerminalReason::MaxTurnsReached) => codape_events::ResultFrame::error(
                    session_id.clone(),
                    codape_events::protocol::result_subtype::ERROR_MAX_TURNS,
                    u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    turns_used,
                ),
                // A run that did not end because the model finished is not a
                // success. These arrive as `Ok(_)` and used to be reported as
                // one: a truncated answer, a detected tool loop or a turn a
                // gate stopped all reached the host as `subtype: success,
                // is_error: false`, so nothing downstream could tell them from
                // a completed task.
                Ok(
                    reason @ (TerminalReason::TokenLimitStop { .. }
                    | TerminalReason::LoopDetected { .. }
                    | TerminalReason::StopHook),
                ) => {
                    let subtype = match reason {
                        // A turn that produced nothing is not a truncated
                        // answer: there was no answer. The distinction is the
                        // whole reason `produced` is on the variant, and it is
                        // what tells a host whether to raise the output
                        // ceiling or shorten the answer.
                        TerminalReason::TokenLimitStop { produced: false } => {
                            codape_events::protocol::result_subtype::ERROR_NO_OUTPUT
                        }
                        TerminalReason::TokenLimitStop { produced: true } => {
                            codape_events::protocol::result_subtype::ERROR_MAX_OUTPUT_TOKENS
                        }
                        TerminalReason::LoopDetected { .. } => {
                            codape_events::protocol::result_subtype::ERROR_LOOP_DETECTED
                        }
                        _ => codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
                    };
                    let mut frame = codape_events::ResultFrame::error(
                        session_id.clone(),
                        subtype,
                        u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        turns_used,
                    );
                    // The text still goes out: it is what the model produced
                    // before the run ended, and dropping it would lose work.
                    frame.result = Some(output.trim().to_string());
                    frame
                }
                // A turn that ran out of its token budget, ended in an engine
                // error, or lost its provider is not a completion either. All
                // three arrive as `Ok(_)` and used to fall through to the
                // success arm, so a failed compaction, an exhausted API retry
                // or a spent budget looked like a finished task with whatever
                // text happened to be printed so far.
                Ok(
                    reason @ (TerminalReason::BudgetExhausted
                    | TerminalReason::Error(_)
                    | TerminalReason::ApiUnavailable { .. }),
                ) => {
                    let message = match &reason {
                        TerminalReason::Error(message)
                        | TerminalReason::ApiUnavailable { message } => message.clone(),
                        _ => "the token budget was exhausted before the task finished".into(),
                    };
                    let mut frame = codape_events::ResultFrame::error(
                        session_id.clone(),
                        codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
                        u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        turns_used,
                    );
                    frame.result = Some(output.trim().to_string());
                    frame
                        .data
                        .insert("error".to_string(), serde_json::Value::String(message));
                    frame
                }
                // A stream that died mid-answer is not a success either: the
                // text above is what arrived before the connection dropped,
                // and a host reading `subtype: success` would present it as the
                // whole answer. It gets its own subtype because the remedy
                // differs from a truncated one — nothing was cut at a ceiling,
                // the transport failed, so re-running is reasonable.
                Ok(TerminalReason::IncompleteAnswer { message }) => {
                    let mut frame = codape_events::ResultFrame::error(
                        session_id.clone(),
                        codape_events::protocol::result_subtype::ERROR_STREAM_INTERRUPTED,
                        u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        turns_used,
                    );
                    frame.result = Some(output.trim().to_string());
                    frame.data.insert(
                        "error".to_string(),
                        serde_json::Value::String(message.clone()),
                    );
                    frame
                }
                Ok(_) => codape_events::ResultFrame::success(
                    session_id.clone(),
                    output.trim(),
                    u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    turns_used,
                ),
                Err(error) => {
                    let mut frame = codape_events::ResultFrame::error(
                        session_id.clone(),
                        codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
                        u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        turns_used,
                    );
                    // The reason goes in the detail field, not the discriminant.
                    frame.data.insert(
                        "error".to_string(),
                        serde_json::Value::String(error.clone()),
                    );
                    frame
                }
            };
            // The engine is back at this point — a completed turn hands it
            // over on `engine_rx` — so its tracker is readable directly. A
            // turn that did not complete never reaches this block; the
            // SIGTERM branch above writes its frame instead.
            if let Some(ref engine) = self.host.session.engine {
                attach_usage_to_frame(&mut frame, engine.cost_tracker());
                attach_timing_to_frame(&mut frame, engine.cost_tracker(), turns_before);
            }
            if let Err(error) = turn.emit_turn_complete(frame) {
                tracing::warn!("could not close the protocol turn: {error}");
            }
            // The answer is on the stream. Everything after this point —
            // teardown, persist, telemetry, the whole return path — is
            // bookkeeping, and bookkeeping does not get to hold the process
            // open past its grace. Re-armed per frame, so the continuation
            // loop's *last* result sets the deadline.
            super::headless::arm_exit_watchdog(super::headless::EXIT_WATCHDOG_GRACE);
            self.host.protocol_sink = Some(sink);
        }

        // Trigger background features on successful turn
        if result.is_ok() {
            self.trigger_background_features(prompt);
        }

        // The title is a session-store artifact. With `--no-session-persistence`
        // nothing ever reads it back — `persist_headless_session` returns
        // early — so asking the model for one is a request whose answer is
        // thrown away. It is also *synchronous*, after the `result` frame has
        // already gone out: a run that finishes seconds before its deadline
        // spends those seconds waiting on this call and is then killed for
        // exceeding it, which reads downstream as a failed run even though
        // every test passed. `path-tracing` in the eleventh terminal-bench
        // batch is exactly that: `result: success` at 892.9 s, SIGTERM at
        // 900 s, exit 124.
        if !self.host.options.no_persistence
            && !self.host.session.effects.title_generated
            && let Some(ref client) = self.host.session.api_client
            && let Ok(title) = prompts::generate_session_title(client.as_ref(), prompt).await
        {
            self.host.session.effects.title_generated = true;
            if let Some(ref mut engine) = self.host.session.engine {
                let mut session = engine.session().clone();
                if session.title.is_none() {
                    session.title = Some(title);
                    engine.set_session(session);
                }
            }
            // The title belongs to the session (resume, `/status`),
            // not to the answer: `-p` output is piped and parsed, so
            // prefixing it with a bracketed notice would corrupt it.
        }

        match result {
            Ok(TerminalReason::ApiUnavailable { message }) => {
                format!(
                    "The AI service is temporarily unavailable. Your conversation context is preserved. Please try again later.\n({message})"
                )
            }
            Ok(reason) => SessionHost::headless_final_output(output, &reason),
            Err(e) => format!("Query failed: {e}"),
        }
    }
}
