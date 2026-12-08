//! The interactive session's UI actions.
//!
//! Everything that rearranges what the person sees and hears while the loop
//! runs: the interactive phase state machine, voice capture, the transcript
//! and activity-log manipulations on [`codape_ui::state::UiState`], the
//! permission overlay sync, the UI protocol frames the headless control
//! reader consumes, and the snapshots that restore a session's transcript.
//! Split out of the REPL monolith (§6.5).

use anyhow::Result;
use codape_core::types::{AgentLifecycleEvent, EngineEvent, ToolCall};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

use codape_core::confirmation_bus::{ConfirmationBus, ConfirmationRequest, ConfirmationResponse};
use codape_core::permissions::PermissionChecker;
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractivePhase {
    Idle,
    Planning,
    Thinking,
    RunningTool(String),
    WaitingForPermission(String),
}

impl InteractivePhase {
    pub fn reset(&mut self) {
        *self = Self::Idle;
    }

    pub fn note_text_delta(&mut self) {
        if !matches!(self, Self::RunningTool(_)) {
            *self = Self::Thinking;
        }
    }

    /// Note that a tool call started, with the label to show for it.
    ///
    /// The label is the phase plus the subject (`Running tests · cargo test -p
    /// codape-cli`) rather than the call's summary verbatim. The summary is a
    /// sentence about the call — `Running cargo test -p codape-cli...` — and a
    /// footer made of prose does not tell a person whether the agent is still
    /// reading or has started the suite, which is the one thing they want from
    /// it during a long turn. Built by the caller so the plan panel can show
    /// the same words the footer does.
    pub fn note_tool_start(&mut self, label: &str) {
        *self = Self::RunningTool(label.to_string());
    }

    pub fn note_tool_end(&mut self) {
        *self = Self::Thinking;
    }

    pub fn note_permission_request(&mut self, tool: &str, args: &serde_json::Value) {
        *self = Self::WaitingForPermission(permission_activity_label(
            &ToolCall::summarize_activity(tool, args),
        ));
    }

    pub fn status_label(&self) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::Planning => Some("Planning...".into()),
            Self::Thinking => Some("Thinking...".into()),
            Self::RunningTool(summary) | Self::WaitingForPermission(summary) => {
                Some(summary.clone())
            }
        }
    }
}

/// Which terminal-notification mechanisms the environment supports.
///
/// Probed once when `run_tui` takes over the terminal, then passed to the
/// event handlers so they do not each re-derive it.
#[derive(Debug, Clone, Copy)]
pub struct NotificationSupport {
    pub osc9: bool,
    pub progress: bool,
    pub inside_tmux: bool,
}

/// The mutable state `run_tui`'s loop carries between iterations.
///
/// These four travelled as separate locals through every handler, which is why
/// each one needed `&mut` arguments threaded through it. Grouping them lets a
/// handler take one borrow, and keeps the "is a permission dialog open?" pairs
/// (`pending_confirmation` and the phase) in step: they are set and cleared
/// together and a split between them is what a stuck dialog looks like.
#[derive(Debug)]
pub struct InteractiveLive {
    pub phase: InteractivePhase,
    /// A permission request that is on screen and still awaiting an answer.
    pub pending_confirmation: Option<ConfirmationRequest>,
    /// Which button a mod-rendered pane currently has focused.
    pub mod_ui_focus: ModUiFocus,
    /// When the transcript was last written during streaming. The 1 s gate
    /// keeps a long turn from rewriting the file on every delta.
    pub last_stream_snapshot: std::time::Instant,
    /// Project-relative paths for `@` completion, read once.
    ///
    /// Walking the tree on every keystroke would make typing an `@` mention
    /// cost a full traversal; a file created after the session starts is
    /// still reachable by typing its full path, and a restart picks it up.
    pub file_list: Option<Arc<Vec<String>>>,
    /// The keystrokes of a chord pressed so far.
    ///
    /// A chord's first half is held here rather than acted on, so `ctrl+x
    /// ctrl+e` can mean one thing while `ctrl+x` alone means another. The
    /// loop expires a held prefix after [`codape_ui::keybindings::CHORD_TIMEOUT`]
    /// and replays the first key as itself.
    pub chord: codape_ui::keybindings::ChordTracker,
    /// When the held prefix was last extended, for the timeout.
    pub chord_deadline: Option<std::time::Instant>,
}

/// What a voice transcription run produced.
#[derive(Debug)]
pub struct VoiceResult {
    /// The transcribed text, or the reason there is none.
    pub outcome: Result<String, String>,
}

/// The channel a voice transcription reports on.
///
/// A transcription can take seconds — a person talks, then a recogniser
/// answers — so it runs off the loop's critical path like a `!` command. The
/// frame keeps drawing while the microphone is open.
pub struct VoiceRuns {
    /// Cloned into each spawned run.
    pub tx: mpsc::UnboundedSender<VoiceResult>,
    /// Taken out once before the TUI loop's `select!`.
    pub rx: Option<mpsc::UnboundedReceiver<VoiceResult>>,
}

impl VoiceRuns {
    /// A channel pair, with the receiving half held for the TUI loop to take.
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { tx, rx: Some(rx) }
    }
}

/// What a `!` command produced, for the row it appends.
#[derive(Debug)]
pub struct ShellCommandResult {
    /// The command as typed, without the `!`.
    pub command: String,
    /// Combined output, as the shell tool reports it.
    pub output: String,
    /// Whether the shell tool reports a failure.
    pub is_error: bool,
}

impl InteractiveLive {
    pub fn new() -> Self {
        Self {
            phase: InteractivePhase::Idle,
            pending_confirmation: None,
            mod_ui_focus: ModUiFocus::default(),
            last_stream_snapshot: std::time::Instant::now(),
            file_list: None,
            chord: codape_ui::keybindings::ChordTracker::default(),
            chord_deadline: None,
        }
    }

    /// The project's file list, computed on first use.
    pub fn project_files(&mut self, cwd: &str) -> Arc<Vec<String>> {
        Arc::clone(self.file_list.get_or_insert_with(|| {
            Arc::new(crate::file_mentions::project_files(std::path::Path::new(
                cwd,
            )))
        }))
    }
}

/// What the interactive loop should do after a key was handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiKeyFlow {
    /// The key was consumed; keep looping.
    Handled,
    /// Ctrl+D: leave the session.
    Quit,
    /// Hand the terminal to `$EDITOR` and take the prompt back.
    ///
    /// A third answer rather than work done inside the key handler because the
    /// editor needs the terminal the loop owns — the alternate screen, raw
    /// mode, the keyboard-enhancement stack — and `handle_key_event` is handed
    /// the state, not the `TerminalUi`. Reporting the intent keeps the
    /// handover in the one place that can perform it.
    ExternalEditor,
    /// Ctrl+Shift+C: put the transcript as drawn on the clipboard.
    ///
    /// A fourth answer for the same reason as [`Self::ExternalEditor`]: the
    /// bytes to copy live in the `TerminalUi`'s frame snapshot, and
    /// `handle_key_event` is handed the state, not the terminal. Reporting the
    /// intent keeps the read — and the notification that says it worked —
    /// where the frame is reachable.
    CopyTranscript,
}

/// Run the configured transcription command and return what it heard.
///
/// Blocking work on the runtime's blocking pool: `Command::output` waits for
/// the process, and a recogniser can take seconds, so it must not sit on a
/// future the loop is polling.
pub async fn run_voice_command(cwd: &str, command: &str) -> Result<String, String> {
    use std::process::Stdio;

    let mut process = tokio::process::Command::new(crate::voice_input::shell_program());
    for argument in crate::voice_input::shell_args(command) {
        process.arg(argument);
    }
    let output = process
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("could not run the voice command: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("the voice command exited with {}", output.status)
        } else {
            stderr.to_string()
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    crate::voice_input::transcript_from_stdout(&stdout)
        .ok_or_else(|| "the voice command printed nothing to transcribe".to_string())
}

pub fn permission_activity_label(summary: &str) -> String {
    if summary.is_empty() {
        "Waiting for permission...".into()
    } else {
        format!("Waiting for permission: {summary}")
    }
}

pub fn normalize_plan_label(label: &str) -> String {
    let trimmed = label.trim();
    let trimmed = trimmed.trim_end_matches('.');
    let trimmed = trimmed.trim_end_matches("...");
    if trimmed.is_empty() {
        "Working".into()
    } else {
        trimmed.into()
    }
}

/// Write a whole `settings.json` document back, creating the directory.
///
/// The same shape the slash commands write: pretty-printed JSON, no atomic
/// rename. Kept here beside the menu rather than in `codape-config` because
/// the file is a document the caller already read and edited, and the write is
/// the last step of that edit rather than a settings operation of its own.
pub fn write_settings_document(
    path: &std::path::Path,
    document: &serde_json::Value,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(document)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    std::fs::write(path, text)
}

/// Put the line aside, or take back the one that was put aside.
///
/// One key, two directions, because there is one slot. With a prompt held, the
/// press takes it back — and anything already on the line is swapped into the
/// slot rather than dropped, so the two never collide: the key always trades
/// what is on the line for what is in the slot, and the only question is
/// whether the slot was empty. That makes "stash, ask something, restore" the
/// two-press path and makes a third press undo the second.
///
/// An empty line with nothing held is a no-op rather than a notice: there is
/// nothing to report, and a message on every press of a key that mostly does
/// nothing would be noise.
pub fn stash_or_restore_input(ui_state: &mut codape_ui::state::UiState) {
    let held = ui_state.stashed_input.take();
    let line = std::mem::take(&mut ui_state.input.text);
    let line_is_blank = line.trim().is_empty();
    ui_state.input.text = held.clone().unwrap_or_default();
    ui_state.input.cursor = ui_state.input.text.len();
    ui_state.input.suggestion = None;
    ui_state.input.history_pos = 0;
    // A blank line is not worth holding: it would make the next press restore
    // nothing and look broken.
    ui_state.stashed_input = if line_is_blank { None } else { Some(line) };
    match (held, ui_state.stashed_input.as_deref()) {
        (Some(_), Some(set_aside)) => {
            let preview = set_aside.lines().next().unwrap_or_default();
            ui_state
                .notifications
                .info(format!("Line swapped; now holding: {preview}"));
        }
        (Some(_), None) => ui_state.notifications.info("Line restored"),
        (None, Some(set_aside)) => {
            let preview = set_aside.lines().next().unwrap_or_default();
            ui_state
                .notifications
                .info(format!("Line set aside: {preview}"));
        }
        // Nothing was on the line and nothing was held.
        (None, None) => {}
    }
}

/// Record a label in the activity log (`/activity`) and report whether it was
/// added.
///
/// This deliberately does not touch the transcript: a tool call already has
/// its own `ToolCall` row, and adding an activity row for it printed every
/// tool call twice.
pub fn record_activity(ui_state: &mut codape_ui::state::UiState, label: &str) -> bool {
    let concise = normalize_plan_label(label);
    let duplicate = ui_state
        .activity_log
        .last()
        .is_some_and(|last| last == &concise);
    if duplicate {
        return false;
    }

    ui_state.activity_log.push(concise);
    if ui_state.activity_log.len() > 25 {
        let excess = ui_state.activity_log.len() - 25;
        ui_state.activity_log.drain(..excess);
    }
    true
}

pub fn push_activity_row(ui_state: &mut codape_ui::state::UiState, label: &str) {
    let concise = normalize_plan_label(label);
    if !record_activity(ui_state, &concise) {
        return;
    }
    ui_state.messages.push(codape_ui::message_list::Message {
        role: codape_ui::message_list::MessageRole::System,
        content: concise.into(),
        tool_name: None,
        streaming: false,
        folded: false,
        image: None,
    });
}

/// Jump the diff pane to the next or previous file.
///
/// The pane is one scrolled column of several files. Paging through it a
/// screen at a time is how a person reads it; jumping file to file is how they
/// look for one. The jump lands on the `diff --git` line, so the file's path
/// is the first thing on screen rather than its tail.
pub fn jump_diff_file(ui_state: &mut codape_ui::state::UiState, forward: bool) {
    use codape_ui::state::LayoutMode;
    if !ui_state.left_pane_is_diff || ui_state.layout_mode == LayoutMode::SinglePane {
        // Nothing to jump in. Say so rather than moving the transcript: the
        // key is only meaningful with a diff on screen, and a silent no-op is
        // indistinguishable from a broken binding.
        ui_state
            .notifications
            .warn("No diff is open: run /diff first");
        return;
    }
    let starts =
        codape_ui::diff::file_starts(&codape_ui::diff::parse_unified(&ui_state.left_pane_content));
    match codape_ui::diff::step_file(&starts, ui_state.left_pane_scroll, forward) {
        Some(target) => {
            ui_state.left_pane_scroll = target;
            // Name the file that was landed on, so a keyboard-only reader
            // knows where the jump went.
            let name = ui_state
                .left_pane_content
                .lines()
                .nth(target)
                .and_then(|line| line.rsplit(" b/").next())
                .unwrap_or("");
            ui_state.notifications.info(format!("diff → {name}"));
        }
        None => ui_state.notifications.info(if forward {
            "Already at the last file"
        } else {
            "Already at the first file"
        }),
    }
}

/// How many bytes a base64 payload stands for.
///
/// The browser shows a size because that is how a person tells a thumbnail
/// from a screenshot, and the payload's own length is a third larger than the
/// thing it encodes. Counted rather than decoded: the padding is what makes
/// the plain `len * 3 / 4` wrong, and this runs over every pending image each
/// time the list opens.
pub fn decoded_size(base64: &str) -> usize {
    let padding = base64
        .as_bytes()
        .iter()
        .rev()
        .take_while(|byte| **byte == b'=')
        .count();
    (base64.len() / 4 * 3).saturating_sub(padding)
}

/// Give the transcript the whole screen, or give the prompt its room back.
///
/// The footer names the key the *table* resolves, not the built-in default:
/// rebinding the toggle has to move the instruction with it, or the one row
/// left on screen tells the person to press something that does nothing.
pub fn toggle_transcript_fullscreen(
    ui_state: &mut codape_ui::state::UiState,
    keybindings: &codape_ui::keybindings::KeyBindings,
) {
    use codape_ui::keybindings::{Action, KeyStroke};

    ui_state.transcript_fullscreen = !ui_state.transcript_fullscreen;
    if !ui_state.transcript_fullscreen {
        ui_state.transcript_footer.clear();
        return;
    }
    let bound = keybindings.strokes(Action::TranscriptFullscreen);
    let keys = if bound.is_empty() {
        String::new()
    } else {
        bound
            .iter()
            .map(KeyStroke::display)
            .collect::<Vec<_>>()
            .join(" or ")
    };
    ui_state.transcript_footer = if keys.is_empty() {
        "Transcript — no key is bound to return to the prompt".to_string()
    } else {
        format!("Transcript — {keys} returns to the prompt")
    };
    // A full-screen reader is usually at the bottom looking for the newest
    // output; leaving the old scroll offset would open on a message they had
    // already read.
    ui_state.messages.scroll_to_bottom();
}

/// Put the transcript as drawn on the clipboard.
///
/// Reads the transcript rectangle recorded by the last frame, not the whole
/// screen: the prompt, the statusline and any permission bar are drawn around
/// the answer and are not what someone pressing this key wants to paste.
///
/// A selection made with the keyboard takes precedence over the whole region:
/// a person who took the trouble to select two paragraphs meant to copy those,
/// and the notification names which of the two happened.
///
/// Says what happened either way. A silent copy is indistinguishable from a
/// key that did nothing, and the failure that actually occurs — no `pbcopy`,
/// `xclip` or `clip` on the machine — is one the person can fix only if they
/// are told.
pub fn copy_transcript_to_clipboard(
    terminal_ui: &codape_ui::terminal::TerminalUi,
    ui_state: &mut codape_ui::state::UiState,
) {
    let selected = ui_state.selection.filter(|selection| !selection.is_empty());
    let (text, what) = match selected {
        Some(selection) => (
            terminal_ui.selected_text(&selection, ui_state.messages.area),
            "the selection",
        ),
        None => (
            terminal_ui.region_text(ui_state.messages.area),
            "the transcript",
        ),
    };
    if text.trim().is_empty() {
        ui_state.notifications.warn(if selected.is_some() {
            "Nothing to copy: the selection is on blank cells"
        } else {
            "Nothing to copy: the transcript is empty on screen"
        });
        return;
    }
    match codape_ui::export::copy_to_clipboard(&text) {
        Ok(()) => {
            ui_state.notifications.success(format!(
                "Copied {what} ({} characters)",
                text.chars().count()
            ));
            // A successful copy ends the selection: the next `ctrl+shift+c` is
            // a fresh copy of the answer, not a repeat of two lines already
            // taken. A failed one keeps it, so the retry copies the same thing.
            ui_state.selection = None;
        }
        Err(error) => ui_state.notifications.err(format!("Copy failed: {error}")),
    }
}

/// Grow the transcript selection with a `shift`+key.
///
/// The first press creates the selection on the newest line, which is where
/// the eye is: the answer being read. `shift+up` twice selects the last three
/// lines and `ctrl+shift+c` copies them.
///
/// Only while nothing owns the keyboard. A dialog's own keys are matched
/// before this table is consulted, and the transcript behind a dialog is not
/// what the person is selecting.
pub fn extend_transcript_selection(
    ui_state: &mut codape_ui::state::UiState,
    extension: codape_ui::keybindings::Action,
) {
    use codape_ui::keybindings::Action as Shortcut;
    use codape_ui::state::TextSelection;

    let area = ui_state.messages.area;
    if area.width == 0 || area.height == 0 {
        return;
    }
    // A selection made before the transcript moved still holds the rows it
    // was given. Growing it from those would walk up from a row the pane no
    // longer has — one press would take a row two above the newest line — so
    // it is trimmed to the pane drawn now before the key adds to it. This is
    // also what keeps the highlight and the copy inside the transcript.
    let selection = ui_state
        .selection
        .get_or_insert_with(|| TextSelection::keyboard_origin(area));
    *selection = selection.clipped_to(area);
    match extension {
        Shortcut::SelectionExtendUp => selection.extend_up(area),
        Shortcut::SelectionExtendDown => selection.extend_down(area),
        Shortcut::SelectionExtendAll => selection.extend_all(area),
        Shortcut::SelectionLast => selection.extend_last(area),
        _ => {}
    }
}

/// Scroll one page, in whichever pane is being read.
///
/// With a diff beside the transcript, PageUp/PageDown are for the diff: that
/// is the pane someone presses the key to move. Everything else keeps the old
/// behaviour of scrolling the transcript.
pub fn scroll_a_page(ui_state: &mut codape_ui::state::UiState, up: bool) {
    let page = ui_state.messages.viewport_height.saturating_sub(2).max(1);
    if ui_state.left_pane_is_diff
        && ui_state.layout_mode != codape_ui::state::LayoutMode::SinglePane
    {
        ui_state.left_pane_scroll = if up {
            ui_state.left_pane_scroll.saturating_sub(page)
        } else {
            ui_state.left_pane_scroll.saturating_add(page)
        };
        return;
    }
    if up {
        ui_state.messages.scroll_up(page);
    } else {
        ui_state.messages.scroll_down_by(page);
    }
}

/// Mark the turn's streamed rows as finished.
///
/// The answer row and the reasoning rows both arrive over the same stream and
/// both end with it. A reasoning row left marked streaming keeps rendering
/// dim, which is the renderer's way of saying "still arriving" about text that
/// has finished arriving.
pub fn finish_streamed_rows(ui_state: &mut codape_ui::state::UiState) {
    if let Some(last) =
        ui_state.messages.messages.iter_mut().rev().find(|msg| {
            msg.role == codape_ui::message_list::MessageRole::Assistant && msg.streaming
        })
    {
        last.streaming = false;
    }
    for msg in &mut ui_state.messages.messages {
        if msg.role == codape_ui::message_list::MessageRole::Thinking {
            msg.streaming = false;
        }
    }
}

/// How a sub-agent's lifecycle reads in the UI.
///
/// The engine emits these, and nothing consumed them — the TUI's event match
/// ended at `_ => {}`, so delegating to a sub-agent looked like a silent pause
/// in the transcript. The agent's own text is deliberately not shown: the Agent
/// tool's result already carries it, and replaying a sub-agent's stream under
/// the main conversation would duplicate it with the wrong author.
pub fn agent_event_label(agent_id: &str, event: &AgentLifecycleEvent) -> Option<String> {
    let short: String = agent_id.chars().take(8).collect();
    Some(match event {
        AgentLifecycleEvent::Started => format!("Sub-agent {short} started"),
        AgentLifecycleEvent::ToolCall { name, .. } => format!("Sub-agent {short}: {name}"),
        AgentLifecycleEvent::Completed { .. } => format!("Sub-agent {short} finished"),
        AgentLifecycleEvent::Idle { reason } => format!("Sub-agent {short} idle ({reason})"),
        AgentLifecycleEvent::Failed { .. } => format!("Sub-agent {short} failed"),
        AgentLifecycleEvent::TextDelta(_) => return None,
    })
}

/// Put a sub-agent's lifecycle on screen: an activity row, and a notification
/// for the transitions a person would want to notice.
pub fn apply_agent_event(
    ui_state: &mut codape_ui::state::UiState,
    agent_id: &str,
    event: &AgentLifecycleEvent,
) {
    let Some(label) = agent_event_label(agent_id, event) else {
        return;
    };
    push_activity_row(ui_state, &label);
    match event {
        AgentLifecycleEvent::Started => ui_state.notifications.info(label),
        AgentLifecycleEvent::Completed { summary } if !summary.trim().is_empty() => {
            ui_state
                .notifications
                .success(format!("{label}: {}", summary.trim()));
        }
        AgentLifecycleEvent::Completed { .. } => ui_state.notifications.success(label),
        AgentLifecycleEvent::Failed { error } => {
            ui_state.notifications.err(format!("{label}: {error}"));
        }
        // A tool call, idle note, or text delta is activity, not something to interrupt for.
        AgentLifecycleEvent::ToolCall { .. }
        | AgentLifecycleEvent::Idle { .. }
        | AgentLifecycleEvent::TextDelta(_) => {}
    }
}

pub fn set_plan_step(ui_state: &mut codape_ui::state::UiState, label: &str) {
    let normalized = normalize_plan_label(label);
    if let Some(current) = ui_state.plan.steps.get_mut(ui_state.plan.current_step) {
        if current.label == normalized && !current.complete {
            ui_state.plan.current_label = Some(normalized);
            return;
        }
        current.complete = true;
    }

    ui_state.plan.steps.push(codape_ui::state::PlanStep {
        label: normalized.clone(),
        complete: false,
    });
    ui_state.plan.current_step = ui_state.plan.steps.len().saturating_sub(1);
    ui_state.plan.current_label = Some(normalized);
}

pub fn complete_plan(ui_state: &mut codape_ui::state::UiState) {
    if let Some(current) = ui_state.plan.steps.get_mut(ui_state.plan.current_step) {
        current.complete = true;
    }
}

/// Copy the tool's todo list into the panel the renderer paints.
///
/// The `TodoWrite` tool owns the list, and it talks to a store inside the
/// dispatcher rather than to the UI. Reading it back after the call is what
/// turns "Wrote 3 todo(s)" into something on screen.
pub fn sync_todo_panel(
    ui_state: &mut codape_ui::state::UiState,
    dispatcher: Option<&codape_tools::RegistryToolDispatcher>,
) {
    let Some(dispatcher) = dispatcher else {
        return;
    };
    let items = dispatcher
        .todo_store()
        .get_all()
        .into_iter()
        .map(|item| codape_ui::state::TodoEntry {
            subject: item.subject,
            description: item.description,
            status: match item.status {
                codape_tools::TodoStatus::Pending => codape_ui::state::TodoStatus::Pending,
                codape_tools::TodoStatus::InProgress => codape_ui::state::TodoStatus::InProgress,
                codape_tools::TodoStatus::Completed => codape_ui::state::TodoStatus::Completed,
            },
        })
        .collect();
    ui_state.todos.set_items(items);
}

pub fn selected_palette_command(ui_state: &codape_ui::state::UiState) -> Option<String> {
    let codape_ui::overlay::Overlay::CommandPalette {
        commands, selected, ..
    } = ui_state.overlays.top()?
    else {
        return None;
    };

    commands
        .get(*selected)
        .and_then(|entry| entry.split_whitespace().next())
        .map(ToString::to_string)
}

/// Decide whether a `!` command may run, and whether a prompt is needed first.
///
/// A `!` line runs a shell command the person typed, so it is gated exactly as
/// a `Bash` tool call would be: the session's permission mode, deny rules, ask
/// rules, and the dangerous-tool default all apply. Doing the check here rather
/// than trusting the dispatcher is deliberate — the dispatcher does not consult
/// the permission checker at all, because the model's calls are already gated
/// by the engine before they reach it.
pub fn shell_command_needs_approval(
    checker: &PermissionChecker,
    command: &str,
    tool_name: &str,
) -> Option<String> {
    let subjects = codape_tools::rule_content_subjects(
        Some(codape_tools::RuleContentField::Scalar("command")),
        &serde_json::json!({ "command": command }),
        &std::path::PathBuf::from("."),
    );
    match checker.check_with_subjects(tool_name, &subjects, None) {
        codape_core::permissions::PermissionResult::Allow
        | codape_core::permissions::PermissionResult::AllowForPath { .. } => None,
        codape_core::permissions::PermissionResult::Ask { reason }
        | codape_core::permissions::PermissionResult::Deny { reason }
        | codape_core::permissions::PermissionResult::Elevated { reason } => Some(reason),
    }
}

/// Replace the `@token` the cursor is inside with `@path`, plus a space.
///
/// The token is replaced whole rather than only up to the cursor: the person
/// may have put the cursor back inside a path they already typed, and leaving
/// the tail of the old token behind would produce `@src/main.rsain.rs`.
pub fn replace_mention(text: &str, cursor: usize, path: &str) -> String {
    let Some((start, _)) = crate::file_mentions::mention_at(text, cursor) else {
        return text.to_string();
    };
    // The token ends at the next whitespace after the cursor.
    let rest = &text[cursor.min(text.len())..];
    let tail = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let end = cursor.min(text.len()) + tail;
    let mut out = String::with_capacity(text.len() + path.len() + 2);
    out.push_str(&text[..start]);
    out.push('@');
    out.push_str(path);
    out.push(' ');
    out.push_str(text[end..].trim_start());
    out
}

pub fn show_detail_overlay(
    ui_state: &mut codape_ui::state::UiState,
    title: impl Into<String>,
    body: impl Into<String>,
) {
    ui_state.overlays.push(codape_ui::overlay::Overlay::Detail {
        title: title.into(),
        body: body.into(),
        scroll: 0,
    });
}

pub fn permission_request_args(arguments: &str) -> serde_json::Value {
    serde_json::from_str(arguments).unwrap_or_else(|_| serde_json::Value::String(arguments.into()))
}

/// Translate one engine event into a frame of the line-delimited protocol.
///
/// `None` for events that are this process's own business — a permission dialog
/// the host cannot answer, an elevation request — rather than something a
/// consumer outside the process acts on. The protocol is what a host reads to
/// follow the conversation, not a mirror of everything the UI does.
pub fn protocol_frame(
    event: &EngineEvent,
    session_id: &str,
    verbose_tool_input: bool,
) -> Option<codape_events::ProtocolMessage> {
    use codape_events::{
        AssistantFrame, MessageBody, ProtocolMessage, SystemFrame, UserFrame, protocol,
    };

    Some(match event {
        // One frame per delta, as the reference streams them.
        EngineEvent::TextDelta(text) => ProtocolMessage::StreamEvent(protocol::StreamEventFrame {
            event: serde_json::json!({
                "type": "content_block_delta",
                "delta": { "type": "text_delta", "text": text },
            }),
            parent_tool_use_id: None,
            session_id: session_id.to_string(),
        }),
        // The same frame shape the provider sends for reasoning, so a host
        // that already understands an Anthropic stream needs no new case to
        // tell it apart from the answer.
        EngineEvent::ThinkingDelta(text) => {
            ProtocolMessage::StreamEvent(protocol::StreamEventFrame {
                event: serde_json::json!({
                    "type": "content_block_delta",
                    "delta": { "type": "thinking_delta", "thinking": text },
                }),
                parent_tool_use_id: None,
                session_id: session_id.to_string(),
            })
        }
        EngineEvent::ToolCallStart {
            id,
            name,
            summary,
            input,
        } => {
            // The summary is a rendering, not the call: `Bash` becomes
            // "Running a command", and a transcript built from that cannot
            // say which command ran. Off by default because the input can be
            // large; `--verbose-tool-input` sends the model's own arguments
            // so the stream can be audited at call level.
            let block_input = if verbose_tool_input {
                input
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({ "summary": summary }))
            } else {
                serde_json::json!({ "summary": summary })
            };
            ProtocolMessage::Assistant(AssistantFrame {
                message: MessageBody::assistant(vec![protocol::tool_use_block(
                    id,
                    name,
                    block_input,
                )]),
                parent_tool_use_id: None,
                session_id: session_id.to_string(),
            })
        }
        EngineEvent::ToolCallEnd { id, result } => ProtocolMessage::User(UserFrame {
            // The tool result is a user-side message in the protocol: it is
            // what the model is sent back, and the host needs to see it there.
            // Images travel with it, or a stream-json consumer would see less
            // than the model did.
            message: MessageBody::user(vec![protocol::tool_result_block_with_images(
                id,
                &result.output,
                &result
                    .images
                    .iter()
                    .map(|image| (image.media_type.clone(), image.data.clone()))
                    .collect::<Vec<_>>(),
            )]),
            parent_tool_use_id: None,
            session_id: session_id.to_string(),
        }),
        EngineEvent::CompactBoundary => ProtocolMessage::System(SystemFrame {
            subtype: "compact_boundary".to_string(),
            session_id: session_id.to_string(),
            data: serde_json::Map::new(),
        }),
        // Compaction outcomes are advisory to a host, and the boundary frame
        // alone cannot say which rung ran, what it aimed at, or how much it
        // removed. A stream that only shows the boundary forces the analysis
        // back to counting frames; the metadata makes the decision legible in
        // the artifact the run already saves.
        EngineEvent::Compaction(event) => ProtocolMessage::System(SystemFrame {
            subtype: "compaction".to_string(),
            session_id: session_id.to_string(),
            data: serde_json::to_value(event)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default(),
        }),
        EngineEvent::Notification { message } => ProtocolMessage::System(SystemFrame {
            subtype: "informational".to_string(),
            session_id: session_id.to_string(),
            data: serde_json::Map::from_iter([(
                "message".to_string(),
                serde_json::Value::String(message.clone()),
            )]),
        }),
        // Mod UI belongs to the surface contract, not to this process: a host
        // following the stream renders the same element tree the terminal
        // does. It travels as a `system` frame because that is the protocol's
        // passthrough for subtype-specific payloads.
        EngineEvent::ModUi(elements) => {
            let elements = serde_json::to_value(elements).ok()?;
            ProtocolMessage::System(SystemFrame {
                subtype: "mod_ui".to_string(),
                session_id: session_id.to_string(),
                data: serde_json::Map::from_iter([("elements".to_string(), elements)]),
            })
        }
        // Panels travel as their own subtype because they are not content: a
        // host that follows the stream applies them to slots it holds rather
        // than appending them, and one that does not keeps the same
        // transcript.
        EngineEvent::ModPanel(updates) => {
            let updates = serde_json::to_value(updates).ok()?;
            ProtocolMessage::System(SystemFrame {
                subtype: "mod_panel".to_string(),
                session_id: session_id.to_string(),
                data: serde_json::Map::from_iter([("updates".to_string(), updates)]),
            })
        }
        _ => return None,
    })
}

/// Requests whose `allow_session` bit is true, keyed by request id.
///
/// Shared between the turn loop (which emits the request) and the stdin
/// reader (which decides whether an `allow_session` answer may become
/// [`ConfirmationResponse::ApproveSession`]).
pub type PermissionSessionApprovals = std::sync::Arc<std::sync::Mutex<HashMap<String, bool>>>;

/// Turn one stdin line into a bus response.
///
/// `None` for anything that is not a usable `control_response`; the reader
/// ignores those lines rather than treating a chatty host as an error.
///
/// An `error` answer denies the tool: failing closed is the only safe reading
/// of "the host could not answer". A session-wide approval is honoured only
/// when the original request offered it — otherwise it degrades to a
/// single-call approval instead of widening silently.
pub fn control_response_from_line(
    line: &str,
    request_allows_session: bool,
) -> Option<(String, ConfirmationResponse)> {
    use codape_events::protocol::{ControlDecision, ControlResponseFrame};

    let frame = ControlResponseFrame::parse_line(line).ok()?;
    let request_id = frame.response.request_id.clone();
    let response = match frame.decision().ok()? {
        ControlDecision::AllowSession if request_allows_session => {
            ConfirmationResponse::ApproveSession
        }
        ControlDecision::Allow | ControlDecision::AllowSession => ConfirmationResponse::Approved,
        ControlDecision::Deny | ControlDecision::Error(_) => ConfirmationResponse::Denied,
    };
    Some((request_id, response))
}

/// Wait for a SIGTERM. Never resolves where there is no SIGTERM to catch.
#[cfg(unix)]
pub async fn wait_for_sigterm(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal.as_mut() {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

/// Windows has no SIGTERM; the branch this backs is disabled there.
///
/// Taking `Option<()>` matches the placeholder the caller declares, and the
/// body never resolves, so the select arm that calls this is inert.
#[cfg(not(unix))]
pub async fn wait_for_sigterm(_signal: &mut Option<()>) {
    std::future::pending::<()>().await;
}

/// Read `control_response` lines from stdin for one turn.
///
/// Unknown and malformed lines are ignored: stdin is shared with whatever
/// else the host sends, and one bad line must not strand the turn. EOF ends
/// the reader silently. The task is aborted when the turn ends.
pub fn spawn_headless_control_reader(
    bus: ConfirmationBus,
    approvals: PermissionSessionApprovals,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::AsyncBufReadExt as _;

    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            // Parse the id once to look up whether this request permitted a
            // session-wide answer; the helper re-parses the same line to
            // apply the mapping.
            let Ok(frame) = codape_events::protocol::ControlResponseFrame::parse_line(&line) else {
                tracing::debug!(line = %line, "ignoring a non-control line on stdin");
                continue;
            };
            let request_id = &frame.response.request_id;
            let allowed = approvals
                .lock()
                .is_ok_and(|approvals| approvals.get(request_id).copied().unwrap_or(false));
            if let Some((request_id, response)) = control_response_from_line(&line, allowed) {
                bus.respond(&request_id, response).await;
            }
        }
    })
}

pub fn sync_permission_overlay(
    ui_state: &mut codape_ui::state::UiState,
    tool: &str,
    args: &str,
    risk_summary: &str,
    always_option: bool,
) {
    ui_state.permission_detail = Some(codape_ui::state::PermissionDetail {
        tool: tool.to_string(),
        args: args.to_string(),
        risk_summary: risk_summary.to_string(),
    });

    if matches!(
        ui_state.overlays.top(),
        Some(codape_ui::overlay::Overlay::PermissionDialog { .. })
    ) {
        ui_state.overlays.pop();
    }

    ui_state
        .overlays
        .push(codape_ui::overlay::Overlay::PermissionDialog {
            tool: tool.to_string(),
            args: args.to_string(),
            risk_summary: risk_summary.to_string(),
            always_option,
        });
}

pub fn clear_permission_overlay(ui_state: &mut codape_ui::state::UiState) {
    ui_state.permission_detail = None;
    ui_state.permission_bar.clear_pending();
    if matches!(
        ui_state.overlays.top(),
        Some(codape_ui::overlay::Overlay::PermissionDialog { .. })
    ) {
        ui_state.overlays.pop();
    }
}

/// Tool results longer than this many lines are folded when a session is
/// resumed, so a replayed session does not dump every historical tool output.
/// Ctrl+O expands them.
pub const RESTORE_FOLD_LINES: usize = 12;

pub fn core_message_to_ui_message(
    message: &codape_core::types::Message,
    tool_names: &std::collections::HashMap<String, String>,
) -> codape_ui::message_list::Message {
    let (role, content, tool_name, folded, image_state) = match (&message.role, &message.content) {
        (codape_core::types::Role::User, codape_core::types::MessageContent::Text(text)) => (
            codape_ui::message_list::MessageRole::User,
            text.clone(),
            None,
            false,
            None,
        ),
        (codape_core::types::Role::Assistant, codape_core::types::MessageContent::Text(text)) => (
            codape_ui::message_list::MessageRole::Assistant,
            text.clone(),
            None,
            false,
            None,
        ),
        (codape_core::types::Role::System, codape_core::types::MessageContent::Text(text)) => (
            codape_ui::message_list::MessageRole::System,
            text.clone(),
            None,
            false,
            None,
        ),
        // The engine stores tool calls on the assistant turn, not on a Tool
        // role. Matching only `Role::Tool` here made a resumed transcript show
        // the raw `ToolCall { .. }` debug dump instead of the call.
        (
            codape_core::types::Role::Assistant | codape_core::types::Role::Tool,
            codape_core::types::MessageContent::ToolCall(call),
        ) => (
            codape_ui::message_list::MessageRole::ToolCall,
            call.activity_summary(),
            Some(call.name.clone()),
            false,
            None,
        ),
        (
            codape_core::types::Role::Tool,
            codape_core::types::MessageContent::ToolResult(result),
        ) => {
            let folded = result.output.lines().count() > RESTORE_FOLD_LINES;
            (
                codape_ui::message_list::MessageRole::ToolResult,
                result.output.clone(),
                // The result carries the call id, not the tool name; the map
                // was built from the calls in the same transcript.
                tool_names.get(&result.tool_call_id).cloned(),
                folded,
                None,
            )
        }
        // An image the person attached. The base64 payload must never reach
        // the debug fallback below — it is megabytes of noise and it would
        // bury the conversation.
        (_, codape_core::types::MessageContent::Image(image)) => {
            let state = codape_ui::transcript_image::ImageState::new(image.clone());
            let caption = state.caption();
            (
                codape_ui::message_list::MessageRole::User,
                caption,
                None,
                false,
                Some(state),
            )
        }
        // A block from a tool the provider ran. It carries its own JSON —
        // search results, a container id — which belongs to the next request,
        // not to the reader; the summary is what the turn looked like live.
        (_, codape_core::types::MessageContent::ServerBlock(server)) => (
            codape_ui::message_list::MessageRole::ToolResult,
            server.summary(),
            server
                .block
                .get("name")
                .and_then(|value| value.as_str())
                .map(str::to_string),
            true,
            None,
        ),
        // A thinking block belongs to the assistant turn it preceded, and it
        // is shown folded like it was live. Dropping it here made a resumed
        // session look like the model had never reasoned at all.
        (_, codape_core::types::MessageContent::Thinking(block)) => (
            codape_ui::message_list::MessageRole::Thinking,
            block.thinking.clone(),
            None,
            true,
            None,
        ),
        (_, content) => (
            codape_ui::message_list::MessageRole::System,
            format!("{content:?}"),
            None,
            false,
            None,
        ),
    };

    codape_ui::message_list::Message {
        role,
        content: content.into(),
        tool_name: tool_name.map(Into::into),
        streaming: false,
        folded,
        image: image_state,
    }
}

pub fn restore_transcript_messages(
    ui_state: &mut codape_ui::state::UiState,
    messages: &[codape_core::types::Message],
) {
    // Tool results carry only the call id. Build the id -> name map first so
    // the restored rows keep their tool identity (needed for labels, the Read
    // highlighter, and a meaningful failure message).
    let mut tool_names = std::collections::HashMap::new();
    for message in messages {
        if let codape_core::types::MessageContent::ToolCall(call) = &message.content {
            tool_names.insert(call.id.clone(), call.name.clone());
        }
    }

    ui_state.messages = codape_ui::message_list::MessageView::new(1000);
    ui_state.messages.start = 0;
    for message in messages {
        // Thinking now restores as its own folded row. Skipping it here was
        // what made a resumed session look like the model had never reasoned.
        ui_state
            .messages
            .push(core_message_to_ui_message(message, &tool_names));
    }
}

pub fn apply_interactive_snapshot(
    ui_state: &mut codape_ui::state::UiState,
    snapshot: &codape_session::session_resume::InteractiveResumeSnapshot,
) {
    ui_state.plan.steps = snapshot
        .plan
        .steps
        .iter()
        .map(|step| codape_ui::state::PlanStep {
            label: step.label.clone(),
            complete: step.complete,
        })
        .collect();
    ui_state.plan.current_step = snapshot.plan.current_step;
    ui_state
        .plan
        .current_label
        .clone_from(&snapshot.plan.current_label);
    ui_state.activity_log.clone_from(&snapshot.activity_log);
}

pub fn build_interactive_snapshot(
    ui_state: &codape_ui::state::UiState,
    session_title: Option<String>,
) -> codape_session::session_resume::InteractiveResumeSnapshot {
    codape_session::session_resume::InteractiveResumeSnapshot {
        session_title,
        plan: codape_session::session_resume::PersistedInteractivePlan {
            steps: ui_state
                .plan
                .steps
                .iter()
                .map(|step| codape_session::session_resume::PersistedPlanStep {
                    label: step.label.clone(),
                    complete: step.complete,
                })
                .collect(),
            current_step: ui_state.plan.current_step,
            current_label: ui_state.plan.current_label.clone(),
        },
        activity_log: ui_state.activity_log.clone(),
    }
}

/// Which button in the most recent mod UI block is focused.
///
/// Focus is terminal state, not part of the host-owned tree, and it lives with
/// the interactive loop. The tree and the transcript index are kept together
/// so a focus change can redraw exactly the message the tree came from.
#[derive(Debug, Default)]
pub struct ModUiFocus {
    pub elements: Vec<codape_core::ui_protocol::UiElement>,
    pub button_ids: Vec<String>,
    pub focused: Option<usize>,
    pub message_index: Option<usize>,
    /// The block's last rendered transcript text, used to confirm that the
    /// message at `message_index` is still this block after a `/clear` or a
    /// session restore.
    pub rendered: Option<String>,
}

impl ModUiFocus {
    /// Adopt a newly rendered block, with no button focused yet.
    pub fn reset(
        &mut self,
        elements: &[codape_core::ui_protocol::UiElement],
        message_index: usize,
    ) {
        self.elements = elements.to_vec();
        self.button_ids = collect_button_ids(elements);
        self.focused = None;
        self.message_index = (!self.button_ids.is_empty()).then_some(message_index);
        self.rendered = Some(codape_ui::mod_elements::render_mod_ui_text(
            elements,
            codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
        ));
    }

    /// Drop focus without forgetting the block.
    pub const fn clear_focus(&mut self) {
        self.focused = None;
    }

    /// The id of the focused button, if any.
    pub fn focused_id(&self) -> Option<&str> {
        self.focused
            .and_then(|index| self.button_ids.get(index))
            .map(String::as_str)
    }

    /// Move focus forward or backward around the buttons.
    pub fn cycle(&mut self, forward: bool) {
        if self.button_ids.is_empty() {
            self.focused = None;
            return;
        }
        self.focused = Some(cycle_mod_ui_focus(
            self.focused,
            self.button_ids.len(),
            forward,
        ));
    }

    /// The number of focusable buttons.
    pub const fn button_count(&self) -> usize {
        self.button_ids.len()
    }

    /// What the transcript needs to draw and hit-test this block.
    ///
    /// A block without buttons owns no focus and no interactive region, so it
    /// needs no spec.
    pub fn spec(&self) -> Option<codape_ui::terminal::ModUiBlockSpec> {
        Some(codape_ui::terminal::ModUiBlockSpec {
            message_index: self.message_index?,
            content: self.rendered.clone()?,
            elements: self.elements.clone(),
            focused: self.focused_id().map(str::to_string),
        })
    }
}

/// The next focused index after cycling around `count` buttons.
///
/// `None` starts at the first button going forward and the last going
/// backwards. Callers guard against `count == 0`.
pub fn cycle_mod_ui_focus(current: Option<usize>, count: usize, forward: bool) -> usize {
    debug_assert!(count > 0);
    match (current, forward) {
        (None, true) => 0,
        (None, false) => count - 1,
        (Some(index), true) => (index + 1) % count,
        (Some(index), false) => (index + count - 1) % count,
    }
}

/// The button ids in one mod UI tree, in render order.
pub fn collect_button_ids(elements: &[codape_core::ui_protocol::UiElement]) -> Vec<String> {
    fn walk(elements: &[codape_core::ui_protocol::UiElement], ids: &mut Vec<String>) {
        for element in elements {
            match element {
                codape_core::ui_protocol::UiElement::Button { id, .. } => ids.push(id.clone()),
                codape_core::ui_protocol::UiElement::Box { children, .. } => walk(children, ids),
                codape_core::ui_protocol::UiElement::Text { .. } => {}
            }
        }
    }

    let mut ids = Vec::new();
    walk(elements, &mut ids);
    ids
}
