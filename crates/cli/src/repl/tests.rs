//! The REPL's integration-style tests, split out of the monolith (6.5).

use super::SessionHost;
use super::commands::{current_git_branch, display_cwd};
use super::headless::{
    MAX_AUTO_MOD_TURNS, ModDrainAction, ModUiKeyAction, mod_ui_key_action, plan_mod_drain,
};
use super::headless::{
    MAX_MOD_PROMPTS_PER_TURN, join_verification_report, truncate_for_row,
    truncate_on_char_boundary, verification_failed, verification_prompt,
};
use super::ui_actions::control_response_from_line;
use super::ui_actions::replace_mention;
use super::ui_actions::restore_transcript_messages;
use super::*;
use crate::repl::ui_actions::cycle_mod_ui_focus;
use codape_agents::manager::TeammateEvent;
use codape_core::api_client::{ApiError, ApiResponse, StreamEvent};
use codape_core::tool_executor::{ToolDispatchOutcome, ToolExecutor as CoreToolExecutor, ToolInfo};
use codape_core::types::AgentLifecycleEvent;
use codape_core::types::running_status;
use codape_core::types::{Message, ToolResult, UsageSummary};
use codape_session::runtime_tools::{
    SessionEffects, prompt_result_command, registry_with, sanitize_prompt_component,
};
use codape_session::session_lifecycle::{
    SnapshotJob, SnapshotWriter, file_changed_input, org_id_from_remote_settings_json,
};
use codape_session::session_lifecycle::{mods_startup_line, strip_agent_hooks};

// ── Verification pass ───────────────────────────────────────────────────

#[test]
fn a_stashed_line_comes_back_and_the_replacement_is_held() {
    let mut ui = codape_ui::state::UiState::new();
    ui.input.text = "first question".into();

    stash_or_restore_input(&mut ui);
    assert!(ui.input.text.is_empty(), "the line went into the slot");
    assert_eq!(ui.stashed_input.as_deref(), Some("first question"));

    ui.input.text = "a quick aside".into();
    stash_or_restore_input(&mut ui);
    // The held line comes back...
    assert_eq!(ui.input.text, "first question");
    // ...and the aside is not dropped: the key trades the two.
    assert_eq!(ui.stashed_input.as_deref(), Some("a quick aside"));
}

#[test]
fn a_stash_into_an_empty_slot_restores_it_and_empties_the_slot() {
    let mut ui = codape_ui::state::UiState::new();
    ui.stashed_input = Some("held".into());
    stash_or_restore_input(&mut ui);
    assert_eq!(ui.input.text, "held");
    assert!(ui.stashed_input.is_none(), "the slot gave its line back");
    // The cursor sits at the end, so typing continues the restored line.
    assert_eq!(ui.input.cursor, ui.input.text.len());
}

#[test]
fn a_blank_line_is_not_worth_holding() {
    let mut ui = codape_ui::state::UiState::new();
    ui.input.text = "   ".into();
    stash_or_restore_input(&mut ui);
    assert!(ui.stashed_input.is_none(), "spaces are not a prompt");
    assert!(ui.input.text.is_empty());
}

#[test]
fn stashing_twice_with_nothing_typed_puts_the_same_line_back() {
    // The third press undoes the second: nothing was typed in between, so
    // the line that left is the line that returns.
    let mut ui = codape_ui::state::UiState::new();
    ui.input.text = "one".into();
    stash_or_restore_input(&mut ui);
    stash_or_restore_input(&mut ui);
    assert_eq!(ui.input.text, "one");
    assert!(ui.stashed_input.is_none());
}

#[test]
fn an_empty_press_with_nothing_held_says_nothing() {
    let mut ui = codape_ui::state::UiState::new();
    let before = ui.notifications.history().len();
    stash_or_restore_input(&mut ui);
    assert_eq!(
        ui.notifications.history().len(),
        before,
        "a no-op is not a notice"
    );
}

#[test]
fn verification_verdict_is_read_from_the_last_clause() {
    let diff = "### git status --porcelain\n M src/lib.rs\n";
    assert!(verification_failed(
        "COVERAGE: src/lib.rs::format_int\nVERIFICATION: FAIL: the spec was rewritten",
        diff
    ));
    assert!(!verification_failed(
        "COVERAGE: src/lib.rs::format_int\n2. 3 tests, 0 failures\nVERIFICATION: PASS",
        diff
    ));
}

#[test]
fn a_pass_without_coverage_is_treated_as_a_failure() {
    let source = "### git status --porcelain\n M src/lib.rs\n";
    let unified = "### git diff\n+++ b/src/lib.rs\n";
    assert!(verification_failed(
        "1. None.\nCOVERAGE: NONE\nVERIFICATION: PASS",
        source
    ));
    // No coverage line at all is just as unproven as an explicit NONE.
    assert!(verification_failed("VERIFICATION: PASS", source));
    assert!(verification_failed(
        "COVERAGE: NONE\nVERIFICATION: PASS",
        unified
    ));
}

#[test]
fn coverage_none_is_exempt_for_tests_docs_and_a_missing_harness() {
    let source = "### git status --porcelain\n M src/lib.rs\n";
    let test_only = "### git status --porcelain\n?? test/new-test.cc\n";
    let docs_only = "### git status --porcelain\n M docs/benchmark.md\n";
    let metadata_only = "### git status --porcelain\n?? .codape/session.json\n";
    assert!(!verification_failed(
        "COVERAGE: test/new-test.cc::new_test\nVERIFICATION: PASS",
        source
    ));
    assert!(!verification_failed(
        "COVERAGE: NONE\nVERIFICATION: PASS",
        test_only
    ));
    assert!(!verification_failed(
        "COVERAGE: NONE\nVERIFICATION: PASS",
        docs_only
    ));
    assert!(!verification_failed(
        "COVERAGE: NONE\nVERIFICATION: PASS",
        metadata_only
    ));
    assert!(!verification_failed(
        "COVERAGE: NONE (no test harness)\nVERIFICATION: PASS",
        source
    ));
}

#[test]
fn the_review_is_appended_below_the_answer() {
    let joined = join_verification_report("done.\n", "  VERIFICATION: PASS\n\n");
    assert_eq!(joined, "done.\n\nVerification:\nVERIFICATION: PASS");
    assert_eq!(
        join_verification_report("", "VERIFICATION: PASS"),
        "Verification:\nVERIFICATION: PASS"
    );
}

#[test]
fn truncation_never_splits_a_character() {
    let text = "αβγδε";
    assert_eq!(truncate_on_char_boundary(text, 100), text);
    // 3 bytes is inside the second two-byte character.
    assert_eq!(truncate_on_char_boundary(text, 3), "α");
    assert_eq!(truncate_on_char_boundary(text, 0), "");
}

#[test]
fn the_review_prompt_asks_five_questions_and_carries_the_diff() {
    let prompt = verification_prompt("fix the call", "diff --git a/x b/x");
    for question in [
        "1. Which test",
        "2. Is that test",
        "3. Did the change",
        "4. Does the diff",
        "5. For the input",
    ] {
        assert!(prompt.contains(question), "missing {question}");
    }
    assert!(prompt.contains("COVERAGE: <test file>::<test name>"));
    assert!(prompt.contains("VERIFICATION: PASS"));
    assert!(prompt.contains("fix the call"));
    assert!(prompt.contains("diff --git a/x b/x"));
}

// ── The test-suite nudge ────────────────────────────────────────────────

use super::headless::{
    looks_like_test_command, session_needs_test_nudge, session_ran_tests, session_tool_call_count,
};

/// An assistant turn carrying one tool call.
fn tool_call_turn(name: &str, input: serde_json::Value) -> Message {
    Message {
        role: codape_core::types::Role::Assistant,
        content: codape_core::types::MessageContent::ToolCall(codape_core::types::ToolCall {
            id: "call-1".to_string(),
            name: name.to_string(),
            input,
        }),
    }
}

fn bash_turn(command: &str) -> Message {
    tool_call_turn("Bash", serde_json::json!({ "command": command }))
}

#[test]
fn test_runner_names_in_a_command_are_recognized() {
    for command in [
        "pytest /app/test_outputs.py",
        "python -m pytest -x",
        "python3 -m unittest discover",
        "cargo test --release",
        "go test ./...",
        "npm test",
        "make test",
        "cd /app && python test_outputs.py 2>&1",
    ] {
        assert!(
            looks_like_test_command(command),
            "not recognized: {command}"
        );
    }
    for command in [
        "ls /app",
        "cat /app/output.csv",
        "python3 /app/anon.py --seed 42",
        "git status",
        "grep -rn import src/",
    ] {
        assert!(
            !looks_like_test_command(command),
            "false positive: {command}"
        );
    }
}

#[test]
fn a_transcript_with_a_test_run_is_left_alone() {
    let messages = vec![
        bash_turn("ls /app"),
        bash_turn("pytest /app/test_outputs.py"),
        bash_turn("cat output.csv"),
        bash_turn("ls /app"),
        bash_turn("cat output.csv"),
    ];
    assert!(session_ran_tests(&messages));
    assert!(!session_needs_test_nudge(&messages));
}

#[test]
fn a_work_session_that_never_ran_a_test_earns_the_nudge() {
    let messages = vec![
        bash_turn("ls /app/input"),
        bash_turn("head -5 /app/input/subjects.csv"),
        bash_turn("python3 /app/anon.py --seed 42"),
        bash_turn("wc -l /app/output/*.csv"),
        bash_turn("head -3 /app/output/subjects.csv"),
    ];
    assert_eq!(session_tool_call_count(&messages), 5);
    assert!(!session_ran_tests(&messages));
    assert!(session_needs_test_nudge(&messages));
}

#[test]
fn a_short_session_is_a_question_not_a_task() {
    let messages = vec![bash_turn("ls /app"), bash_turn("cat /app/README.md")];
    assert!(!session_needs_test_nudge(&messages));
}

#[test]
fn non_shell_calls_do_not_count_as_test_runs() {
    let messages = vec![
        tool_call_turn("Write", serde_json::json!({ "file_path": "/app/x.py" })),
        bash_turn("ls"),
        bash_turn("ls"),
        bash_turn("ls"),
        bash_turn("ls"),
    ];
    assert!(!session_ran_tests(&messages));
    assert!(session_needs_test_nudge(&messages));
}

// ── Mod UI focus ────────────────────────────────────────────────────────

#[test]
fn mod_ui_keys_map_to_focus_and_activation_only_when_focused() {
    use crossterm::event::{KeyCode, KeyModifiers};

    assert_eq!(
        mod_ui_key_action(KeyCode::Tab, KeyModifiers::NONE, None, 2),
        Some(ModUiKeyAction::FocusNext),
        "Tab starts focus on the first button"
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::Tab, KeyModifiers::NONE, Some(0), 2),
        Some(ModUiKeyAction::FocusNext)
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::BackTab, KeyModifiers::SHIFT, Some(0), 2),
        Some(ModUiKeyAction::FocusPrevious)
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::Tab, KeyModifiers::SHIFT, Some(1), 2),
        Some(ModUiKeyAction::FocusPrevious)
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::Enter, KeyModifiers::NONE, Some(1), 2),
        Some(ModUiKeyAction::Activate)
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::Esc, KeyModifiers::NONE, Some(1), 2),
        Some(ModUiKeyAction::ClearFocus)
    );
}

#[test]
fn mod_ui_keys_leave_ordinary_typing_alone() {
    use crossterm::event::{KeyCode, KeyModifiers};

    assert_eq!(
        mod_ui_key_action(KeyCode::Char('a'), KeyModifiers::NONE, Some(0), 2),
        None,
        "typing must reach the input line"
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::Backspace, KeyModifiers::NONE, Some(0), 2),
        None
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::Enter, KeyModifiers::NONE, None, 2),
        None,
        "Enter submits when no button is focused"
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::Esc, KeyModifiers::NONE, None, 2),
        None
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::BackTab, KeyModifiers::SHIFT, None, 2),
        None,
        "unfocused Shift+Tab still belongs to the permission bar"
    );
    assert_eq!(
        mod_ui_key_action(KeyCode::Tab, KeyModifiers::NONE, Some(0), 0),
        None,
        "a block with no buttons has no focus"
    );
}

#[test]
fn focus_cycles_and_wraps() {
    assert_eq!(cycle_mod_ui_focus(None, 3, true), 0);
    assert_eq!(cycle_mod_ui_focus(None, 3, false), 2);
    assert_eq!(cycle_mod_ui_focus(Some(2), 3, true), 0);
    assert_eq!(cycle_mod_ui_focus(Some(0), 3, false), 2);
}

#[test]
fn mod_ui_focus_walks_nested_buttons_and_clears() {
    use codape_core::ui_protocol::UiElement;

    let tree = vec![
        UiElement::Box {
            title: None,
            children: vec![
                UiElement::Button {
                    label: "A".to_string(),
                    id: "a".to_string(),
                },
                UiElement::Button {
                    label: "B".to_string(),
                    id: "b".to_string(),
                },
            ],
        },
        UiElement::Button {
            label: "C".to_string(),
            id: "c".to_string(),
        },
    ];

    let mut focus = ModUiFocus::default();
    focus.reset(&tree, 7);
    assert_eq!(focus.button_count(), 3);
    assert_eq!(focus.focused_id(), None);
    assert_eq!(focus.message_index, Some(7));

    focus.cycle(true);
    assert_eq!(focus.focused_id(), Some("a"));
    focus.cycle(false);
    assert_eq!(focus.focused_id(), Some("c"));

    focus.clear_focus();
    assert_eq!(focus.focused_id(), None);

    focus.reset(
        &[UiElement::Text {
            text: "nothing to press".to_string(),
            style: codape_core::ui_protocol::UiStyle::Plain,
        }],
        9,
    );
    assert_eq!(focus.button_count(), 0);
    assert_eq!(
        focus.message_index, None,
        "a block without buttons owns no keyboard focus"
    );
}

/// A hook executor that records what fired, for the lifecycle tests.
#[derive(Clone, Default)]
struct RecordingHookExecutor {
    events: Arc<std::sync::Mutex<Vec<(String, String, std::collections::HashMap<String, String>)>>>,
}

#[async_trait::async_trait]
impl codape_core::hook_executor::HookExecutor for RecordingHookExecutor {
    async fn fire_hook(
        &self,
        event_name: &str,
        input: &str,
        context: &std::collections::HashMap<String, String>,
    ) -> codape_core::hook_executor::HookFireResult {
        self.events
            .lock()
            .expect("the recording hook lock is not poisoned")
            .push((event_name.to_string(), input.to_string(), context.clone()));
        codape_core::hook_executor::HookFireResult::default()
    }
}

/// `/init` is the product's setup action: a successful run queues
/// `Setup`, while an error result must not.
#[test]
fn setup_is_queued_only_for_a_successful_init() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

    repl.sync_command_state("init", &CommandResult::success("Initialized project"));
    assert_eq!(repl.host.pending_setup.as_deref(), Some("/init"));

    repl.host.pending_setup = None;
    repl.sync_command_state("init", &CommandResult::error("permission denied"));
    assert!(
        repl.host.pending_setup.is_none(),
        "a failed /init must not queue the Setup hook"
    );
}

/// Only `/init` queues setup; another successful command leaves the flag
/// alone.
#[test]
fn a_non_init_command_does_not_queue_setup() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.sync_command_state("version", &CommandResult::success("Codape 0.1.0"));
    assert!(repl.host.pending_setup.is_none());
}

/// The async drain fires the queued `Setup` hook exactly once and clears
/// the flag, so the next turn cannot replay it.
#[tokio::test]
async fn draining_setup_fires_the_hook_exactly_once_and_clears_it() {
    let mut repl = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    let recorder = RecordingHookExecutor::default();
    let events = Arc::clone(&recorder.events);
    repl.host
        .session
        .engine
        .as_mut()
        .expect("with_engine installs an engine")
        .set_hooks(Arc::new(recorder));

    repl.sync_command_state("init", &CommandResult::success("Initialized project"));
    repl.host.drain_pending_setup_hook().await;

    assert!(
        repl.host.pending_setup.is_none(),
        "the drain must clear the flag"
    );
    {
        let recorded = events.lock().expect("the recording hook lock is clean");
        assert_eq!(
            recorded.len(),
            1,
            "Setup fired more than once: {recorded:?}"
        );
        assert_eq!(recorded[0].0, "Setup");
        assert_eq!(recorded[0].1, "/init");
        assert_eq!(
            recorded[0].2.get("command").map(String::as_str),
            Some("/init")
        );
    }

    repl.host.drain_pending_setup_hook().await;
    assert_eq!(
        events
            .lock()
            .expect("the recording hook lock is clean")
            .len(),
        1,
        "a second drain fired the hook again"
    );
}

#[test]
fn command_context_carries_the_session_feature_flags() {
    // The command context used to be built with an empty map, so a command
    // that asked whether its flag was on always heard "no".
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.host.options.feature_flags =
        codape_config::flags::FeatureFlags::parse("+voice_mode,+heapdump");
    let ctx = repl.build_context();
    assert!(ctx.is_feature_enabled("voice_mode"));
    assert!(ctx.is_feature_enabled("heapdump"));
    assert!(!ctx.is_feature_enabled("ultraplan"));
}

#[tokio::test]
async fn macro_command_defines_lists_runs_and_deletes() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

    let mut out = Vec::new();
    repl.execute_command("/macro define greet /version", &mut out)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&out).contains("Defined macro 'greet'"));

    let mut out = Vec::new();
    repl.execute_command("/macro list", &mut out).await.unwrap();
    assert!(String::from_utf8_lossy(&out).contains("greet"));

    let mut out = Vec::new();
    repl.execute_command("/macro run greet", &mut out)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out).contains("Codape"),
        "the macro did not run its command: {}",
        String::from_utf8_lossy(&out)
    );

    let mut out = Vec::new();
    repl.execute_command("/macro delete greet", &mut out)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&out).contains("Deleted macro 'greet'"));
    assert!(!repl.host.macro_registry.has("greet"));
}

#[tokio::test]
async fn a_named_macro_can_run_a_builtin_command() {
    // Macro expansion used to call the registry-only helper, so a macro
    // whose segment was a built-in (here /exit) did nothing in headless
    // mode. It now goes through the full entry path.
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.host.macro_registry.define("bye", vec!["/exit".into()]);
    let mut out = Vec::new();
    repl.execute_command("/bye", &mut out).await.unwrap();
    assert!(!repl.host.running, "the macro's built-in did not run");
}

#[tokio::test]
async fn agents_command_lists_follows_and_reads_logs() {
    let mut repl = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );

    // With nothing spawned, `list` says so rather than printing an empty table.
    let mut out = Vec::new();
    repl.execute_command("/agents list", &mut out)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out).contains("No agents have been spawned"),
        "{}",
        String::from_utf8_lossy(&out)
    );

    // `follow <id>` swaps the manager-wide subscription for a filtered one.
    let mut out = Vec::new();
    repl.execute_command("/agents follow agent-42", &mut out)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&out).contains("agent-42"));
    assert_eq!(
        repl.host.agents.observable_rx.as_ref().unwrap().agent_id(),
        Some("agent-42"),
        "the production subscription should be filtered to the followed agent"
    );

    // `follow all` restores the manager-wide subscription.
    let mut out = Vec::new();
    repl.execute_command("/agents follow all", &mut out)
        .await
        .unwrap();
    assert!(
        repl.host
            .agents
            .observable_rx
            .as_ref()
            .unwrap()
            .agent_id()
            .is_none(),
        "`all` should clear the per-agent filter"
    );

    // A log for an agent that never ran is empty, not an error.
    let mut out = Vec::new();
    repl.execute_command("/agents logs repl-test-never-ran", &mut out)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out).contains("No logged events"),
        "{}",
        String::from_utf8_lossy(&out)
    );

    let mut out = Vec::new();
    repl.execute_command("/agents logs", &mut out)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&out).contains("Usage: /agents logs"));

    let mut out = Vec::new();
    repl.execute_command("/agents wat", &mut out).await.unwrap();
    assert!(String::from_utf8_lossy(&out).contains("Unknown /agents subcommand"));
}

/// A definition with nothing spawned is still listed.
///
/// "No agents have been spawned" alone read as "there are no agents" while
/// `.codape/agents/` defined several, which is the state a fresh project is
/// in right after someone writes their first agent file.
#[tokio::test]
async fn agents_command_lists_definitions_with_nothing_spawned() {
    let mut repl = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    let manager = repl.host.agents.manager.as_ref().expect("manager").clone();
    manager
        .lock()
        .await
        .register_custom_agent(codape_agents::CustomAgentDef {
            name: "reviewer".into(),
            system_prompt: "Review the diff.".into(),
            allowed_tools: Vec::new(),
            model: None,
            max_tokens: None,
            output_schema: None,
            description: Some("Reviews diffs".into()),
        });

    let mut out = Vec::new();
    repl.execute_command("/agents list", &mut out)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("1 agent definition(s):"), "{text}");
    assert!(text.contains("reviewer"), "{text}");
    assert!(text.contains("No agents have been spawned"), "{text}");
}

/// `EnterPlanMode` is a tool, and the mode it changes lives on the
/// engine's checker. Without the switch installed into the dispatcher the
/// call answered "true" and the session kept editing.
#[tokio::test]
async fn enter_plan_mode_tool_moves_the_session_s_own_mode() {
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
    repl.with_no_persistence(true);
    repl.apply_cli_config();

    let checker = repl
        .host
        .session
        .engine
        .as_ref()
        .expect("engine")
        .permission_checker();
    assert_eq!(checker.lock().unwrap().mode(), PermissionMode::Default);

    let dispatcher = repl.host.agents.dispatcher.clone().expect("dispatcher");
    let entered = dispatcher
        .execute("call-1", "EnterPlanMode", &serde_json::json!({}))
        .await;
    assert!(!entered.result.is_error, "{:?}", entered.result);
    assert_eq!(
        checker.lock().unwrap().mode(),
        PermissionMode::Plan,
        "the tool did not enter plan mode on the session's checker"
    );
    // Plan mode is only real if the checker now refuses a mutation.
    assert!(matches!(
        checker.lock().unwrap().check("Write", None),
        codape_core::permissions::PermissionResult::Deny { .. }
    ));

    let exited = dispatcher
        .execute("call-2", "ExitPlanMode", &serde_json::json!({}))
        .await;
    assert!(!exited.result.is_error, "{:?}", exited.result);
    assert_eq!(
        checker.lock().unwrap().mode(),
        PermissionMode::Default,
        "leaving plan mode did not restore the mode it replaced"
    );
}

/// The tool result row is not the plan: a `TodoWrite` call puts the list
/// in the dispatcher's store, and the panel is painted from there.
#[tokio::test]
async fn a_todo_write_result_fills_the_todo_panel() {
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
    repl.with_no_persistence(true);
    let dispatcher = repl.host.agents.dispatcher.clone().expect("dispatcher");
    let outcome = dispatcher
        .execute(
            "call-1",
            "TodoWrite",
            &serde_json::json!({"todos": [
                {"subject": "read the parser", "status": "completed"},
                {"subject": "port the tokenizer", "status": "in_progress"},
                {"subject": "run the tests", "status": "pending"}
            ]}),
        )
        .await;
    assert!(!outcome.result.is_error, "{:?}", outcome.result);

    let mut ui_state = codape_ui::state::UiState::default();
    let mut live = InteractiveLive::new();
    repl.apply_engine_event(
        EngineEvent::ToolCallEnd {
            id: "call-1".into(),
            result: ToolResult {
                tool_call_id: "call-1".into(),
                output: outcome.result.output,
                is_error: false,
                images: Vec::new(),
            },
        },
        &mut live,
        &mut ui_state,
        NotificationSupport {
            osc9: false,
            progress: false,
            inside_tmux: false,
        },
    );

    let rows = ui_state.todos.render_rows();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[0], ('✓', "read the parser".to_string()));
    assert_eq!(rows[1], ('■', "port the tokenizer".to_string()));
    assert_eq!(rows[2], ('□', "run the tests".to_string()));
    assert_eq!(ui_state.todos.display_height(), 3);
}

#[test]
fn tool_events_are_recorded_in_telemetry() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let store = codape_telemetry::TelemetryStore::open(file.path()).unwrap();
    let (handle, _uploader) = codape_telemetry::TelemetryHandle::new(&store, None);

    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_telemetry_handle(Some(handle.clone()));
    repl.host
        .record_engine_event_telemetry(&EngineEvent::ToolCallStart {
            id: "call-1".into(),
            name: "Read".into(),
            summary: "read a file".into(),
            input: None,
        });
    repl.host
        .record_engine_event_telemetry(&EngineEvent::ToolCallEnd {
            id: "call-1".into(),
            result: ToolResult {
                tool_call_id: "call-1".into(),
                output: "ok".into(),
                is_error: false,
                images: Vec::new(),
            },
        });
    handle.shutdown();

    let store = codape_telemetry::TelemetryStore::open(file.path()).unwrap();
    let events = store.pending_events(10).unwrap();
    assert!(
        events.iter().any(|event| event.event_type == "tool_used"),
        "tool_used was not recorded: {events:?}"
    );
}

#[test]
fn startup_preferences_from_settings_are_applied() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_startup_preferences(
        Some(true),
        Some("light".into()),
        Some("[model] [branch]".into()),
    );
    repl.apply_cli_config();
    assert!(repl.ui.vim_mode_enabled, "vim_mode was not applied");
    assert_eq!(repl.ui.current_theme, "light");
    let mut statusline = codape_ui::statusline::Statusline::new();
    repl.sync_statusline(&mut statusline);
    assert_eq!(
        statusline.format.as_deref(),
        Some("[model] [branch]"),
        "statusline.format was not applied"
    );
}

/// Ported from kimi-code's message-replay contract: a resumed transcript
/// must not show provider thinking, must keep each tool result's identity,
/// and must fold a long historical output.
#[test]
fn resume_projection_keeps_thinking_folded_and_folds_long_tool_output() {
    use codape_core::types::{MessageContent, Role, ThinkingBlock, ToolCall, ToolResult};
    use codape_ui::message_list::MessageRole;

    let call = ToolCall {
        id: "call_1".into(),
        name: "Read".into(),
        input: serde_json::json!({"file_path": "src/lib.rs"}),
    };
    let result = |output: &str| codape_core::types::Message {
        role: Role::Tool,
        content: MessageContent::ToolResult(ToolResult {
            tool_call_id: "call_1".into(),
            output: output.into(),
            is_error: false,
            images: Vec::new(),
        }),
    };
    let messages = vec![
        codape_core::types::Message {
            role: Role::Assistant,
            content: MessageContent::Thinking(ThinkingBlock {
                thinking: "provider state".into(),
                signature: "sig".into(),
            }),
        },
        codape_core::types::Message {
            role: Role::Assistant,
            content: MessageContent::ToolCall(call),
        },
        result("short output"),
        result(&"line\n".repeat(20)),
    ];

    let mut ui = codape_ui::state::UiState::new();
    restore_transcript_messages(&mut ui, &messages);
    let rows = &ui.messages.messages;

    // Thinking restores as its own folded row. Dropping it made a resumed
    // session look like the model had never reasoned, which is exactly the
    // state a person resumes to inspect.
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].role, MessageRole::Thinking);
    assert!(rows[0].folded, "restored reasoning should start folded");
    assert_eq!(rows[0].content.as_str(), "provider state");
    assert_eq!(rows[1].role, MessageRole::ToolCall);
    assert_eq!(rows[1].tool_name.as_deref(), Some("Read"));
    assert_eq!(rows[2].role, MessageRole::ToolResult);
    assert_eq!(
        rows[2].tool_name.as_deref(),
        Some("Read"),
        "a tool result must keep the name of the call it answers"
    );
    assert!(!rows[2].folded);
    assert!(rows[3].folded, "a long historical output should be folded");
}

/// Themes installed as files under `~/.codape/themes` must reach the
/// manager both startup and `/theme` apply from.
#[test]
fn custom_theme_files_are_available_at_runtime() {
    let tmp = tempfile::tempdir().unwrap();
    let theme_json = r##"{"name":"my-theme","background":"#1a1a2e","foreground":"#e0e0e0","dim":"#666666","accent":"#4a9eff","accent_secondary":"#00bcd4","statusbar_bg":"#333333","statusbar_fg":"#ffffff","error":"#e74c3c","warning":"#f39c12","success":"#2ecc71","border":"#444444","selection_bg":"#2a2a4a","selection_fg":"#ffffff","input_bg":"#111111","input_fg":"#eeeeee","overlay_bg":"#111111","overlay_border":"#666666","vim_normal":"#4a9eff","vim_insert":"#2ecc71","notif_info":"#4a9eff","notif_warning":"#f39c12","notif_error":"#e74c3c"}"##;
    std::fs::write(tmp.path().join("mine.json"), theme_json).unwrap();

    let repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    let manager = repl.theme_manager_at(tmp.path().to_path_buf());
    assert!(manager.get_theme("my-theme").is_some());
    assert!(manager.get_theme("dark").is_some());
}

/// `/trust` is the only way to change the decision from inside a session,
/// so it has to say what the standing decision is, write the new one, and
/// admit that the running session still holds the old one.
#[test]
fn the_trust_command_reports_changes_and_admits_a_restart_is_needed() {
    let workspace = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_string_lossy().into_owned();
    std::fs::create_dir_all(workspace.path().join(".codape")).unwrap();
    std::fs::write(
        workspace.path().join(".codape/settings.json"),
        serde_json::json!({
            "config_version": 4,
            "hooks": [{"event": "PreToolUse", "command": "true"}],
            "permissions": {"allow": ["Bash(npm test)"]}
        })
        .to_string(),
    )
    .unwrap();

    let repl = ReplLoop::new(cwd.clone(), ModelId::sonnet());
    let record_path = codape_config::trust_record_path(config.path());

    // Before any decision, the report names what is at stake.
    let report = repl.handle_trust_command_at(&[], config.path());
    assert!(report.contains("no decision recorded"), "{report}");
    assert!(report.contains("hook"), "{report}");
    assert!(report.contains("pre-approved"), "{report}");

    let trusted = repl.handle_trust_command_at(&["yes".into()], config.path());
    assert!(trusted.contains("Restart"), "{trusted}");
    assert_eq!(
        codape_config::TrustRecord::load(&record_path).decision(&cwd),
        Some(true)
    );

    // Asking again now reports the decision this session was started with,
    // and that asking to change it still costs a restart.
    assert!(
        repl.handle_trust_command_at(&[], config.path())
            .contains("trusted")
    );

    let forgotten = repl.handle_trust_command_at(&["no".into()], config.path());
    assert!(forgotten.contains("Restart"), "{forgotten}");
    assert_eq!(
        codape_config::TrustRecord::load(&record_path).decision(&cwd),
        None,
        "forget should remove the key, not record a \"no\""
    );
    // Forgetting twice is not an error, just a no-op worth saying.
    assert!(
        repl.handle_trust_command_at(&["no".into()], config.path())
            .contains("no recorded decision")
    );

    let usage = repl.handle_trust_command_at(&["maybe".into()], config.path());
    assert!(usage.contains("Usage: /trust"), "{usage}");
}

/// The transcript must end up holding exactly the session history, while
/// the UI only ever hands over the tail. Appending a tail to a file that
/// already has it would duplicate every message; appending after a
/// compaction would keep a tail the session dropped.
#[test]
fn the_transcript_writer_appends_tails_and_rewrites_after_a_shrink() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_string_lossy().into_owned();
    let repl = ReplLoop::new(cwd.clone(), ModelId::sonnet());
    let store = codape_memory::transcript::TranscriptStore::new(
        codape_session::session_resume::transcript_dir(&cwd),
    );
    let session_id = "session-under-test";

    let history =
        |n: usize| -> Vec<Message> { (0..n).map(|i| Message::user(format!("m{i}"))).collect() };
    let texts = |messages: Vec<Message>| -> Vec<String> {
        messages
            .into_iter()
            .map(|message| match message.content {
                codape_core::types::MessageContent::Text(text) => text,
                _ => String::new(),
            })
            .collect()
    };

    // First write is a rewrite: nothing is known to exist yet.
    repl.host.persist_transcript(session_id, &history(2));
    // Then two tails of one message each.
    repl.host.persist_transcript(session_id, &history(3));
    repl.host.persist_transcript(session_id, &history(4));
    // And a compaction that leaves one message.
    repl.host.persist_transcript(session_id, &history(1));

    // Dropping the sink joins the writer, so the queue is on disk.
    *repl.host.transcript.lock().unwrap() = None;

    let on_disk = texts(store.read_all(session_id).expect("transcript reads back"));
    assert_eq!(
        on_disk,
        ["m0"],
        "a rewind left a stale tail in the transcript"
    );
}

/// A sink writing the same history twice must not duplicate it: the
/// per-second streaming snapshot calls this repeatedly with no change.
#[test]
fn persisting_an_unchanged_history_writes_nothing() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_string_lossy().into_owned();
    let repl = ReplLoop::new(cwd.clone(), ModelId::sonnet());
    let store = codape_memory::transcript::TranscriptStore::new(
        codape_session::session_resume::transcript_dir(&cwd),
    );
    let messages = vec![Message::user("only"), Message::assistant("once")];

    repl.host.persist_transcript("s", &messages);
    repl.host.persist_transcript("s", &messages);
    repl.host.persist_transcript("s", &messages);
    *repl.host.transcript.lock().unwrap() = None;

    assert_eq!(store.read_all("s").expect("transcript reads back").len(), 2);
}

/// A queued write that failed on disk is reported back to the sink, and
/// the next persist is a rewrite instead of an append: an append that
/// failed left the file missing the messages the count says it has, and
/// the gap used to stay on disk forever — `/resume` read a broken
/// history with no hint why.
#[test]
fn a_failed_write_upgrades_the_next_persist_to_a_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let writer = SnapshotWriter::start(dir.path().to_path_buf()).expect("the thread starts");
    // A session id with a path separator fails `sanitize_session_id`, so
    // the job cannot land on disk.
    writer.send(
        "bad/id",
        SnapshotJob::Append {
            messages: vec![Message::user("never lands")],
        },
    );
    // The queue is synchronous from here on only if the thread has
    // processed it; the send happens on another thread, so poll the flag.
    let mut failed = false;
    for _ in 0..100 {
        if writer.take_failure() {
            failed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(failed, "the disk failure was not reported back to the sink");
    // The flag clears on read: one failure upgrades exactly one persist.
    assert!(!writer.take_failure());
    // Drop the sender so the thread ends.
    drop(writer);
}

/// A workspace that grants nothing is never asked about, so `/trust` says
/// that instead of implying a decision is pending.
#[test]
fn the_trust_command_says_a_quiet_workspace_needs_no_decision() {
    let workspace = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let repl = ReplLoop::new(
        workspace.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );

    let report = repl.handle_trust_command_at(&[], config.path());
    assert!(report.contains("grant nothing"), "{report}");
}

#[test]
fn command_context_reports_installed_hooks_and_mcp_state() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.host.hooks.active = 2;
    let ctx = repl.build_context();
    assert_eq!(ctx.active_hooks, 2, "the hook count was not reported");
    assert!(
        !ctx.mcp_connected,
        "a session with no MCP manager must report disconnected"
    );
}

#[test]
fn resume_resolution_handles_exact_unique_ambiguous_and_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let repl = ReplLoop::new(cwd.clone(), ModelId::sonnet());

    // An exact id needs only the transcript file.
    let transcripts = codape_session::session_resume::transcript_dir(&cwd);
    std::fs::create_dir_all(&transcripts).unwrap();
    std::fs::write(transcripts.join("sess-exact.jsonl"), "").unwrap();
    assert_eq!(
        repl.host
            .resolve_resume_session_id(Some("sess-exact"))
            .unwrap(),
        "sess-exact"
    );

    // A fragment resolves through the index.
    codape_session::session_resume::index_saved_session(
        &cwd,
        "sess-a",
        Some("deploy pipeline"),
        &[],
    );
    assert_eq!(
        repl.host.resolve_resume_session_id(Some("deploy")).unwrap(),
        "sess-a"
    );

    // Two matches are listed, not guessed.
    codape_session::session_resume::index_saved_session(
        &cwd,
        "sess-b",
        Some("deploy rollback"),
        &[],
    );
    let error = repl
        .host
        .resolve_resume_session_id(Some("deploy"))
        .expect_err("an ambiguous fragment must be refused");
    assert!(error.contains("matches several"), "{error}");
    assert!(
        error.contains("sess-a") && error.contains("sess-b"),
        "{error}"
    );

    // No match falls through to the transcript-load error path.
    assert_eq!(
        repl.host
            .resolve_resume_session_id(Some("nothing-matches"))
            .unwrap(),
        "nothing-matches"
    );
}

#[test]
fn command_context_includes_recent_command_lines() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.command_history.append("model", &["opus".into()]);
    repl.command_history.append("diff", &[]);
    let ctx = repl.build_context();
    assert!(ctx.recent_commands.contains(&"/model opus".to_string()));
    assert!(ctx.recent_commands.contains(&"/diff".to_string()));
}

#[tokio::test]
async fn disabled_slash_commands_skip_builtins_and_macros() {
    // `--disable-slash-commands` used to clear the registry only: the
    // built-ins and macro expansion still ran, so the flag hid commands
    // from `/help` without disabling them.
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_no_slash_commands(true);
    // Production applies the flag through `apply_cli_config`, which is
    // also what clears the registry.
    repl.apply_cli_config();
    repl.host
        .macro_registry
        .define("show-help", vec!["/help".into()]);

    let mut out = Vec::new();
    repl.execute_command("/help", &mut out).await.unwrap();
    let direct = String::from_utf8_lossy(&out).into_owned();
    assert!(
        !direct.contains("Available commands"),
        "built-in /help ran despite the flag: {direct}"
    );

    let mut out = Vec::new();
    repl.execute_command("/show-help", &mut out).await.unwrap();
    let via_macro = String::from_utf8_lossy(&out).into_owned();
    assert!(
        !via_macro.contains("Available commands"),
        "a macro expanded despite the flag: {via_macro}"
    );
}

#[derive(Clone)]
struct StubToolExecutor {
    tools: Vec<ToolInfo>,
}

#[async_trait::async_trait]
impl CoreToolExecutor for StubToolExecutor {
    fn list_tools(&self) -> Vec<ToolInfo> {
        self.tools.clone()
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        _tool_name: &str,
        _input: &serde_json::Value,
    ) -> ToolDispatchOutcome {
        ToolDispatchOutcome {
            result: ToolResult {
                tool_call_id: tool_call_id.to_string(),
                output: "ok".into(),
                is_error: false,
                images: Vec::new(),
            },
        }
    }
}

#[derive(Clone)]
struct FixedResultToolExecutor {
    output: String,
    is_error: bool,
}

#[async_trait::async_trait]
impl CoreToolExecutor for FixedResultToolExecutor {
    async fn execute(
        &self,
        tool_call_id: &str,
        _tool_name: &str,
        _input: &serde_json::Value,
    ) -> ToolDispatchOutcome {
        ToolDispatchOutcome {
            result: ToolResult {
                tool_call_id: tool_call_id.to_string(),
                output: self.output.clone(),
                is_error: self.is_error,
                images: Vec::new(),
            },
        }
    }
}

/// Two-turn API double: the sub-agent must read `note.txt` with the real
/// tool dispatcher before it can produce the successful final answer.
#[derive(Clone)]
struct ReadThenAnswerApi {
    call: Arc<std::sync::Mutex<usize>>,
    expected_contents: &'static str,
}

#[async_trait::async_trait]
impl ApiClient for ReadThenAnswerApi {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(self.clone())
    }

    async fn create_message(
        &self,
        _system: &str,
        messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        let call = {
            let mut call = self.call.lock().unwrap();
            *call += 1;
            *call
        };
        let usage = UsageSummary {
            input_tokens: 1,
            output_tokens: 1,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };
        if call == 1 {
            return Ok(ApiResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "child_read".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "note.txt"}),
                }],
                thinking: None,
                usage,
                stop_reason: "tool_use".into(),
                server_blocks: Vec::new(),
            });
        }

        let saw_tool_output = messages
            .iter()
            .any(|message| message.to_string().contains(self.expected_contents));
        Ok(ApiResponse {
            content: if saw_tool_output {
                "sub-agent read the file"
            } else {
                "sub-agent could not read the file"
            }
            .into(),
            tool_calls: Vec::new(),
            thinking: None,
            usage,
            stop_reason: "end_turn".into(),
            server_blocks: Vec::new(),
        })
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        Box::pin(futures::stream::empty())
    }
}

/// Counts the turn's own requests, so a test can tell "the turn ran" from
/// "only the side queries around it ran".
///
/// A headless turn goes through `submit_streaming`, and this stream is
/// empty, so the turn produces no text at all — the answer string is not a
/// usable signal. The count is.
#[derive(Clone)]
struct CountingApi {
    turn_requests: Arc<std::sync::Mutex<usize>>,
    /// What a side query (a hook's `prompt`, a title, a classifier) answers.
    side_answer: &'static str,
    /// Text the turn's own stream delivers. `None` keeps the stream empty,
    /// which is what most of these tests want: the answer string is not a
    /// usable signal and the request count is.
    stream_answer: Option<&'static str>,
    /// Side queries (non-streaming `create_message`) that reached the model.
    side_requests: Arc<std::sync::Mutex<usize>>,
}

impl CountingApi {
    fn new() -> Self {
        Self {
            turn_requests: Arc::new(std::sync::Mutex::new(0)),
            side_answer: "Side query answer",
            stream_answer: None,
            side_requests: Arc::new(std::sync::Mutex::new(0)),
        }
    }

    /// A turn whose stream actually answers, so a non-streaming request
    /// can only be a side query (the title).
    fn with_stream_answer(answer: &'static str) -> Self {
        Self {
            stream_answer: Some(answer),
            ..Self::new()
        }
    }

    /// A side query that answers with hook JSON, for the hook kinds that run
    /// through the session's model client.
    fn answering_hooks_with(answer: &'static str) -> Self {
        Self {
            turn_requests: Arc::new(std::sync::Mutex::new(0)),
            side_answer: answer,
            stream_answer: None,
            side_requests: Arc::new(std::sync::Mutex::new(0)),
        }
    }

    fn turn_requests(&self) -> usize {
        *self.turn_requests.lock().unwrap()
    }

    /// Side queries sent after the turn — title generation and the like.
    fn side_requests(&self) -> usize {
        *self.side_requests.lock().unwrap()
    }
}

#[async_trait::async_trait]
impl ApiClient for CountingApi {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(self.clone())
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        *self.side_requests.lock().unwrap() += 1;
        Ok(ApiResponse {
            content: self.side_answer.into(),
            tool_calls: Vec::new(),
            thinking: None,
            usage: UsageSummary {
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: "end_turn".into(),
            server_blocks: Vec::new(),
        })
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        *self.turn_requests.lock().unwrap() += 1;
        if let Some(answer) = self.stream_answer {
            return Box::pin(futures::stream::iter(vec![
                StreamEvent::TextDelta(answer.into()),
                StreamEvent::StopReason("end_turn".into()),
                StreamEvent::StreamEnd,
            ]));
        }
        Box::pin(futures::stream::empty())
    }
}

/// A model client that changes a watched file during the turn and waits
/// for the `FileChanged` hook to acknowledge it.
///
/// Waiting on the marker rather than sleeping a fixed time makes the
/// headless watcher test deterministic: the turn cannot finish before the
/// hook has run.
#[cfg(feature = "hot-reload")]
#[derive(Clone)]
struct FileChangingApi {
    watched: std::path::PathBuf,
    marker: std::path::PathBuf,
}

#[cfg(feature = "hot-reload")]
#[async_trait::async_trait]
impl ApiClient for FileChangingApi {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(self.clone())
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        Ok(ApiResponse {
            content: String::new(),
            tool_calls: Vec::new(),
            thinking: None,
            usage: UsageSummary {
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: "end_turn".into(),
            server_blocks: Vec::new(),
        })
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        std::fs::write(&self.watched, "changed during the turn").unwrap();

        // Give the watcher and the hook subprocess a bounded window. If
        // the hook never runs the test fails on the assertion, not by
        // hanging forever.
        for _ in 0..200 {
            if self.marker.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        Box::pin(futures::stream::empty())
    }
}

#[test]
fn parse_empty_returns_none() {
    assert!(parse_input("").is_none());
    assert!(parse_input("   ").is_none());
}

#[test]
fn parse_command() {
    let result = parse_input("/clear").unwrap();
    assert_eq!(result.0, "clear");
    assert_eq!(result.1, [] as [std::string::String; 0]);
}

#[test]
fn parse_command_with_args() {
    let result = parse_input("/model sonnet").unwrap();
    assert_eq!(result.0, "model");
    assert_eq!(result.1, vec!["sonnet"]);
}

#[test]
fn parse_message() {
    let result = parse_input("Hello, world!").unwrap();
    assert_eq!(result.0, "message");
    assert_eq!(result.1, vec!["Hello, world!"]);
}

#[test]
fn parse_command_multiple_args() {
    let result = parse_input("/btw this is important").unwrap();
    assert_eq!(result.0, "btw");
    assert_eq!(result.1, vec!["this", "is", "important"]);
}

#[test]
fn repl_loop_new() {
    let loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
    assert!(!loop_obj.host.commands.is_empty());
}

#[test]
fn arc_tool_executor_forwards_list_tools() {
    let tool = ToolInfo {
        name: "Read".into(),
        description: "read".into(),
        input_schema: serde_json::json!({"type":"object"}),
        kind: codape_core::tool_executor::ToolKind::Client,
    };
    let inner: Arc<dyn CoreToolExecutor + Send + Sync> =
        Arc::new(StubToolExecutor { tools: vec![tool] });
    let wrapped = ArcToolExecutor(inner);
    let tools = wrapped.list_tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "Read");
}

#[test]
fn plugin_fallback_executor_advertises_primary_tools() {
    let tool = ToolInfo {
        name: "Read".into(),
        description: "read".into(),
        input_schema: serde_json::json!({"type":"object"}),
        kind: codape_core::tool_executor::ToolKind::Client,
    };
    let inner: Arc<dyn CoreToolExecutor + Send + Sync> =
        Arc::new(StubToolExecutor { tools: vec![tool] });
    let primary = ArcToolExecutor(inner);
    let plugin = Arc::new(codape_plugins::tool_executor::PluginToolExecutor::new(
        Arc::new(codape_plugins::plugins::PluginManager::new()),
    ));
    let wrapped = PluginToolFallbackExecutor { primary, plugin };
    let tools = wrapped.list_tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "Read");
}

#[tokio::test]
async fn plugin_fallback_preserves_primary_tool_errors_that_mention_not_found() {
    let primary_output = "Skill 'frontend-design' not found.\nAvailable skills: pdf".to_string();
    let inner: Arc<dyn CoreToolExecutor + Send + Sync> = Arc::new(FixedResultToolExecutor {
        output: primary_output.clone(),
        is_error: true,
    });
    let primary = ArcToolExecutor(inner);
    let plugin = Arc::new(codape_plugins::tool_executor::PluginToolExecutor::new(
        Arc::new(codape_plugins::plugins::PluginManager::new()),
    ));
    let wrapped = PluginToolFallbackExecutor { primary, plugin };

    let result = wrapped
        .execute(
            "tool_1",
            "Skill",
            &serde_json::json!({"skill":"frontend-design"}),
        )
        .await
        .result;

    assert_eq!(result.output, primary_output);
    assert!(result.is_error);
}

#[tokio::test]
async fn plugin_fallback_runs_only_when_primary_tool_is_missing() {
    let inner: Arc<dyn CoreToolExecutor + Send + Sync> = Arc::new(FixedResultToolExecutor {
        output: "tool 'PluginCommand' not found in registry".into(),
        is_error: true,
    });
    let primary = ArcToolExecutor(inner);
    let plugin = Arc::new(codape_plugins::tool_executor::PluginToolExecutor::new(
        Arc::new(codape_plugins::plugins::PluginManager::new()),
    ));
    let wrapped = PluginToolFallbackExecutor { primary, plugin };

    let result = wrapped
        .execute("tool_1", "PluginCommand", &serde_json::json!({}))
        .await
        .result;

    assert_eq!(result.output, "Plugin tool 'PluginCommand' not found");
    assert!(result.is_error);
}

#[test]
fn repl_session_new() {
    let session = ReplSession::new("s1".into(), "Test".into());
    assert_eq!(session.id, "s1");
    assert!(session.active);
    assert_eq!(session.message_count, 0);
}

#[tokio::test]
async fn headless_command() {
    let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
    let result = loop_obj.run_headless("/status").await.unwrap();
    assert!(result.contains("System Status"));
}

#[tokio::test]
async fn headless_message_without_engine() {
    let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
    let result = loop_obj.run_headless("Hello").await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("QueryEngine"),
        "expected QueryEngine in error: {err}"
    );
}

/// A no-output stall terminal is the one that gets the re-submission.
#[test]
fn only_a_no_output_stall_terminal_asks_for_the_resubmission() {
    use codape_core::engine::TerminalReason;
    let stall = Some(TerminalReason::TokenLimitStop { produced: false });
    assert!(
        ReplLoop::terminal_is_a_stall(stall.as_ref()),
        "the thinking-only ceiling stall is the shape that killed a wal run"
    );
    // A run that produced text is a truncated answer, not a stall: the
    // remedy is a shorter answer, and the artifact continuation owns the
    // missing-deliverable case.
    assert!(!ReplLoop::terminal_is_a_stall(Some(
        &TerminalReason::TokenLimitStop { produced: true }
    )));
    // A completed turn needs nothing.
    assert!(!ReplLoop::terminal_is_a_stall(Some(
        &TerminalReason::Completed
    )));
    // A missing terminal (interactive paths do not set it) does nothing.
    assert!(!ReplLoop::terminal_is_a_stall(None));
    // Commands never get the re-submission, whatever the terminal said.
}

/// The stall continuation re-runs the turn exactly once and consumes the
/// recorded terminal, so a second stall is reported rather than re-asked.
#[tokio::test]
async fn the_stall_continuation_runs_once() {
    let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
    // No engine: the re-submission errors, and the error is what the caller
    // sees — the run does not silently swallow the stall.
    loop_obj.host.last_terminal =
        Some(codape_core::engine::TerminalReason::TokenLimitStop { produced: false });
    let result = loop_obj
        .continue_after_stall(
            Ok("Query completed (TokenLimitStop { produced: false })".into()),
            "do the task",
        )
        .await;
    assert!(
        result.is_err(),
        "the re-submission ran and surfaced: {result:?}"
    );
    assert!(
        loop_obj.host.last_terminal.is_none(),
        "the recorded terminal is consumed by the continuation"
    );
    // A non-stall terminal leaves the result untouched.
    loop_obj.host.last_terminal = Some(codape_core::engine::TerminalReason::Completed);
    let untouched = Ok("done".to_string());
    let result = loop_obj
        .continue_after_stall(untouched, "do the task")
        .await
        .unwrap();
    assert_eq!(result, "done", "a completed turn is not re-submitted");
}

#[tokio::test]
async fn headless_help() {
    let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
    let result = loop_obj.run_headless("/help").await.unwrap();
    assert!(result.contains("System Status") || result.contains("Available"));
}

/// A mod's UI block joins the headless output at the point the event was
/// drained, instead of being printed live from the event loop.
#[tokio::test]
async fn headless_output_contains_a_rendered_mod_ui_block() {
    let mut repl = ReplLoop::new("/src".into(), ModelId::sonnet());
    let (tx, rx) = mpsc::unbounded_channel();
    repl.host.session.event_rx = Some(rx);
    tx.send(EngineEvent::ModUi(vec![
        codape_core::ui_protocol::UiElement::Box {
            title: Some("Mods".to_string()),
            children: vec![codape_core::ui_protocol::UiElement::Button {
                label: "Retry".to_string(),
                id: "retry".to_string(),
            }],
        },
    ]))
    .unwrap();

    let mut output = String::new();
    repl.drain_events(&mut output);

    assert!(output.contains("┌─ Mods"), "{output}");
    assert!(output.contains("[Retry]"), "{output}");
    assert!(output.ends_with('\n'), "{output:?}");
}

/// A notice staged by a mod is a text element and reaches headless output
/// through the same `ModUi` path as a rendered UI block.
#[tokio::test]
async fn headless_output_contains_a_mod_notice() {
    let mut repl = ReplLoop::new("/src".into(), ModelId::sonnet());
    let (tx, rx) = mpsc::unbounded_channel();
    repl.host.session.event_rx = Some(rx);
    tx.send(EngineEvent::ModUi(vec![
        codape_core::ui_protocol::UiElement::Text {
            text: "the mod noticed something".to_string(),
            style: codape_core::ui_protocol::UiStyle::Notice,
        },
    ]))
    .unwrap();

    let mut output = String::new();
    repl.drain_events(&mut output);

    assert!(output.contains("the mod noticed something"), "{output:?}");
    assert!(output.ends_with('\n'), "{output:?}");
}

/// Headless output must be exactly what the model produced. The old path
/// read the file named in the prompt and either appended its content or
/// rewrote the model's bytes to strip a duplicate of it; a prompt naming a
/// file could therefore print file content the model never emitted.
#[test]
fn headless_output_is_the_model_output_verbatim() {
    let output = "The answer is 4.".to_string();
    let formatted = SessionHost::headless_final_output(output.clone(), &TerminalReason::Completed);
    assert_eq!(
        formatted, output,
        "a completed turn must return the model's bytes unchanged"
    );
}

/// A prompt that names a file must not turn into that file's content.
#[test]
fn headless_output_never_reads_the_prompt_named_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "pub fn secret() {}").unwrap();

    // The formatter takes no prompt and touches no filesystem, so the only
    // thing it can return is the model's output.
    let model_output = "I summarized src/lib.rs without printing it.".to_string();
    let formatted =
        SessionHost::headless_final_output(model_output.clone(), &TerminalReason::Completed);
    assert_eq!(formatted, model_output);
    assert!(
        !formatted.contains("pub fn secret"),
        "file content leaked into headless output: {formatted}"
    );
}

/// A non-completed turn still carries the reason, so the caller is not left
/// guessing why the run stopped.
#[test]
fn headless_output_annotates_abnormal_termination() {
    let formatted = SessionHost::headless_final_output(
        "partial answer".to_string(),
        &TerminalReason::MaxTurnsReached,
    );
    assert!(formatted.starts_with("partial answer"));
    assert!(formatted.contains("MaxTurnsReached"));
}

/// A headless answer whose stream died says so in words a reader can act
/// on, and the partial text still comes first.
#[test]
fn headless_output_says_when_an_answer_may_be_incomplete() {
    let formatted = SessionHost::headless_final_output(
        "the first half".to_string(),
        &TerminalReason::IncompleteAnswer {
            message: "connection reset mid-body".to_string(),
        },
    );
    assert!(formatted.starts_with("the first half"), "{formatted:?}");
    assert!(
        formatted.contains("may be incomplete"),
        "the reader was not told the answer might be cut short: {formatted:?}"
    );
    // A `Debug` dump of the transport error is noise in a piped answer;
    // the sentence above it is what the reader needs.
    assert!(!formatted.contains("connection reset"), "{formatted:?}");
}

#[test]
fn session_effects_default() {
    let effects = SessionEffects::default();
    assert_eq!(
        effects.prompt_profiles,
        [] as [codape_core::PromptProfile; 0]
    );
    assert!(effects.append_system_prompt.is_none());
    assert!(effects.allowed_tools_override.is_none());
    assert_eq!(effects.extra_context, [] as [std::string::String; 0]);
    assert!(!effects.title_generated);
}

#[test]
fn apply_command_effects_from_profile() {
    let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
    let result = CommandResult::success("advisor mode")
        .with_prompt_profile(codape_core::query_profiles::PromptProfile::Advisor);
    loop_obj.apply_command_effects(&result);
    assert_eq!(loop_obj.host.session.effects.prompt_profiles.len(), 1);
    assert_eq!(
        loop_obj.host.session.effects.prompt_profiles[0],
        codape_core::query_profiles::PromptProfile::Advisor
    );
}

#[test]
fn build_submit_options_includes_effects() {
    let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
    loop_obj.host.session.effects.prompt_profiles = vec![
        codape_core::query_profiles::PromptProfile::Advisor,
        codape_core::query_profiles::PromptProfile::Reviewer,
    ];
    let options = loop_obj.host.build_submit_options();
    assert!(options.custom_system_prompt.is_some());
    let prompt = options.custom_system_prompt.unwrap();
    assert!(prompt.contains("senior technical advisor"));
    assert!(prompt.contains("code review specialist"));
    assert_eq!(
        options.allowed_tools_override.unwrap(),
        vec!["Read", "Grep"]
    );
    assert!(!options.handle_elicitation);
}

#[test]
fn current_git_branch_falls_back() {
    let branch = current_git_branch("/nonexistent");
    assert_eq!(branch, "");
}

/// The home directory is written `~`, and only when it is the whole path
/// prefix: a sibling directory whose name merely starts with the home's
/// must not be folded into it.
#[test]
fn display_cwd_folds_only_the_actual_home() {
    let home = home::home_dir().expect("a home directory");
    let home = home.display().to_string();

    assert_eq!(display_cwd(&home), "~");
    assert_eq!(display_cwd(&format!("{home}/work/codape")), "~/work/codape");

    // `/Users/sam` must not claim `/Users/samantha`.
    let sibling = format!("{home}antha/project");
    assert_eq!(display_cwd(&sibling), sibling);
}

#[test]
fn display_cwd_leaves_a_path_outside_the_home_alone() {
    assert_eq!(display_cwd("/definitely/not/home"), "/definitely/not/home");
}

/// The welcome page reports what `sync_statusline` pushed: the provider
/// label the orchestrator captured and the directory folded to `~`.
#[test]
fn syncing_the_statusline_carries_the_provider_and_the_directory() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_provider_label("Anthropic API".into());
    let mut statusline = codape_ui::statusline::Statusline::new();
    repl.sync_statusline(&mut statusline);

    assert_eq!(statusline.provider, "Anthropic API");
    assert_eq!(statusline.cwd, "/tmp");
}

/// The completion palette must not swallow the list a command opens.
///
/// Every slash command runs while its own `/` palette is up — it is what
/// the person typed the name into. A guard of `is_active` counted that
/// palette as a dialog and dropped the list, so `/plugin` echoed its name
/// and drew nothing beneath it. The callers ask `has_modal`, and this
/// pins the two questions to the same answer so the inner check cannot
/// disagree with the outer one again.
#[test]
fn a_list_opens_under_a_completion_palette() {
    let mut ui_state = codape_ui::state::UiState::new();
    ui_state
        .overlays
        .push(codape_ui::overlay::Overlay::CommandPalette {
            query: "/plu".into(),
            commands: vec!["/plugin - View or manage plugins".into()],
            selected: 0,
        });

    ReplLoop::open_list(
        &mut ui_state,
        codape_ui::picker::Picker::new("Plugins", vec![]),
    );

    assert!(
        matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::List(_))
        ),
        "the list was dropped while a palette was up"
    );
    // The palette is gone rather than buried: it would come back on Esc
    // still listing the command that has already run.
    assert_eq!(
        ui_state.overlays.len(),
        1,
        "the stale palette is still under the list"
    );
}

/// A real dialog still refuses the list, so the fix did not remove the guard.
#[test]
fn a_list_does_not_stack_on_a_dialog() {
    let mut ui_state = codape_ui::state::UiState::new();
    ui_state
        .overlays
        .push(codape_ui::overlay::Overlay::Confirm {
            message: "Run it?".into(),
        });

    ReplLoop::open_list(
        &mut ui_state,
        codape_ui::picker::Picker::new("Plugins", vec![]),
    );

    assert!(
        matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::Confirm { .. })
        ),
        "a list was stacked over a dialog"
    );
}

#[test]
fn interactive_phase_labels_track_activity() {
    let mut phase = InteractivePhase::Planning;
    assert_eq!(phase.status_label().as_deref(), Some("Planning..."));

    phase.note_text_delta();
    assert_eq!(phase.status_label().as_deref(), Some("Thinking..."));

    // The shell tool is classified by its command, so the footer says
    // what the agent is doing *and* what it is doing it to.
    let input = serde_json::json!({"command": "cargo test -p codape-cli"});
    phase.note_tool_start(&running_status(
        "Bash",
        Some(&input),
        &ToolCall::summarize_activity("Bash", &input),
    ));
    assert_eq!(
        phase.status_label().as_deref(),
        Some("Running tests · cargo test -p codape-cli")
    );

    phase.note_permission_request("Read", &serde_json::json!({"file_path":"src/lib.rs"}));
    assert_eq!(
        phase.status_label().as_deref(),
        Some("Waiting for permission: Reading src/lib.rs...")
    );

    phase.note_tool_end();
    assert_eq!(phase.status_label().as_deref(), Some("Thinking..."));

    phase.reset();
    assert!(phase.status_label().is_none());
}

/// Pick the hook command for this platform.
///
/// The hook engine runs commands through `sh -c` on Unix and `cmd /C` on
/// Windows, so a test command has to be written for the shell it will
/// actually meet.
fn platform_hook_command(unix: &str, windows: &str) -> String {
    if cfg!(windows) {
        windows.to_string()
    } else {
        unix.to_string()
    }
}

/// The TUI path uses the same firing routine as the headless one: one
/// event per path, the reference input, and the batch in `paths`. A PTY
/// test of the interactive loop is not practical here, so this pins the
/// handler the TUI calls.
#[cfg(feature = "hot-reload")]
#[tokio::test]
async fn tui_file_changed_handler_fires_one_reference_shaped_event_per_path() {
    let mut repl = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    let recorder = RecordingHookExecutor::default();
    let events = Arc::clone(&recorder.events);
    repl.host
        .session
        .engine
        .as_mut()
        .expect("with_engine installs an engine")
        .set_hooks(Arc::new(recorder));

    let batch = FileChangeBatch {
        paths: vec!["/tmp/a.txt".into(), "/tmp/b.txt".into()],
        kind: "change",
    };
    repl.fire_file_changed_hook(&batch).await;

    let recorded = events.lock().expect("the recording hook lock is clean");
    assert_eq!(recorded.len(), 2, "one event per path: {recorded:?}");
    for (index, path) in ["/tmp/a.txt", "/tmp/b.txt"].iter().enumerate() {
        let (event, input, context) = &recorded[index];
        assert_eq!(event, "FileChanged");
        let parsed: serde_json::Value = serde_json::from_str(input).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"file_path": path, "event": "change"})
        );
        assert_eq!(
            context.get("paths").map(String::as_str),
            Some("/tmp/a.txt\n/tmp/b.txt"),
            "the batch context must keep both paths together"
        );
    }
}

/// A `hooks` block in settings used to be parsed, validated, and then
/// dropped: the engine kept the no-op executor it is constructed with, so a
/// configured hook never ran. This pins the install, not the registry —
/// `codape-hooks` has its own tests for loading.
#[tokio::test]
async fn hooks_from_settings_run_before_the_turn() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("hook-ran");
    let hooks = serde_json::json!([{
        "event": "UserPromptSubmit",
        // The hook's sandbox workspace is its configured `cwd`; without
        // one it is this process's directory, and the marker in the temp
        // directory would be outside the policy on Windows.
        "cwd": temp.path().to_string_lossy(),
        // The hook engine runs hooks through `sh -c` on Unix and
        // `cmd /C` on Windows, so the command has to be written for one.
        "command": platform_hook_command(
            &format!("touch {} && echo '{{}}'", marker.display()),
            &format!("echo hook-ran> \"{}\" & echo {{}}", marker.display()),
        ),
    }]);

    let api = CountingApi::new();
    let mut repl = ReplLoop::with_engine(
        Box::new(api.clone()),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_hooks(Some(hooks));
    repl.apply_cli_config();

    repl.run_headless("Hello").await.unwrap();

    assert!(
        marker.exists(),
        "the configured hook never ran — settings hooks are not installed on the engine"
    );
    assert_eq!(
        api.turn_requests(),
        1,
        "a hook that answered 'continue' should not have stopped the turn"
    );
}

/// The `FileChanged` input is the reference shape for every kind the
/// watcher can report. The path is the file that changed, not a batch.
#[test]
fn file_changed_input_names_one_path_and_its_kind() {
    for kind in ["change", "add", "unlink"] {
        let input: serde_json::Value =
            serde_json::from_str(&file_changed_input("/tmp/watched.txt", kind)).unwrap();
        assert_eq!(
            input,
            serde_json::json!({"file_path": "/tmp/watched.txt", "event": kind}),
            "the FileChanged input drifted from the reference shape"
        );
    }
}

/// A headless one-shot has no event loop, so it must keep its own watcher
/// alive for the turn. The watched path is a real temp file and the change
/// happens during the model request, not from a mock event.
#[cfg(feature = "hot-reload")]
#[tokio::test]
async fn headless_run_fires_file_changed_for_a_real_file_change() {
    let temp = tempfile::tempdir().unwrap();
    let watched = temp.path().join("watched.txt");
    std::fs::write(&watched, "before").unwrap();
    let marker = temp.path().join("file-changed-hook-ran");

    let hooks = serde_json::json!([{
        "event": "FileChanged",
        // Static watch configuration, the path a FileChanged hook wants
        // observed.
        "watch": watched.to_string_lossy(),
        "cwd": temp.path().to_string_lossy(),
        "command": platform_hook_command(
            &format!("touch {} && echo '{{}}'", marker.display()),
            &format!("echo changed> \"{}\" & echo {{}}", marker.display()),
        ),
    }]);

    let api = FileChangingApi {
        watched: watched.clone(),
        marker: marker.clone(),
    };
    let mut repl = ReplLoop::with_engine(
        Box::new(api),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_hooks(Some(hooks));
    repl.apply_cli_config();

    repl.run_headless("Hello").await.unwrap();

    assert!(
        marker.exists(),
        "the headless run did not fire FileChanged for a changed watched file"
    );
    assert_eq!(
        std::fs::read_to_string(&watched).unwrap(),
        "changed during the turn",
        "the test's file change did not happen during the turn"
    );
}

/// A headless run with `--no-session-persistence` must not ask the model
/// for a title.
///
/// The title is only ever read back from the session store, which
/// `persist_headless_session` skips in this mode — so the request is pure
/// latency after the `result` frame. `path-tracing` in the eleventh
/// terminal-bench batch passed all four tests and was still recorded as a
/// failed run: its result frame went out at 892.9 s and the title call was
/// still in flight when the 900 s timer fired.
#[tokio::test]
async fn headless_without_persistence_does_not_generate_a_title() {
    let temp = tempfile::tempdir().unwrap();
    let api = CountingApi::with_stream_answer("Done.");
    let mut repl = ReplLoop::with_engine(
        Box::new(api.clone()),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_no_persistence(true);
    repl.apply_cli_config();

    repl.run_headless("Hello").await.unwrap();

    assert_eq!(
        api.side_requests(),
        0,
        "a headless run with no session store still asked for a title"
    );
    assert_eq!(
        repl.host.current_session_title(),
        None,
        "a title was generated that nothing can persist or read back"
    );
}

/// The counterpart: with persistence on, the title is still generated, so
/// the guard above did not turn the feature off for everyone.
#[tokio::test]
async fn headless_with_persistence_still_generates_a_title() {
    let temp = tempfile::tempdir().unwrap();
    let api = CountingApi::new();
    let mut repl = ReplLoop::with_engine(
        Box::new(api.clone()),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.apply_cli_config();

    repl.run_headless("Hello").await.unwrap();

    assert!(
        api.side_requests() > 0,
        "the title query stopped running even with persistence enabled"
    );
}

/// A hook that cannot answer is a failure, and on a gating event a failure
/// denies: the turn must not reach the model. Without the install this test
/// would pass for the wrong reason, which is why it counts requests rather
/// than asserting on an answer the empty stream never produces.
#[tokio::test]
async fn a_hook_that_cannot_answer_stops_the_turn() {
    let temp = tempfile::tempdir().unwrap();
    let hooks = serde_json::json!([{
        "event": "UserPromptSubmit",
        "command": "exit 3",
    }]);

    let api = CountingApi::new();
    let mut repl = ReplLoop::with_engine(
        Box::new(api.clone()),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_hooks(Some(hooks));
    repl.apply_cli_config();

    repl.run_headless("Hello").await.unwrap();

    assert_eq!(
        api.turn_requests(),
        0,
        "a hook that failed was treated as 'continue' and the turn ran anyway"
    );
}

/// A `prompt` hook runs through the session's own model client — the wiring
/// `repl.rs` does when it installs the registry. An answer of `stop` must
/// keep the turn from reaching the model at all.
#[tokio::test]
async fn a_prompt_hook_answering_stop_keeps_the_turn_from_the_model() {
    let temp = tempfile::tempdir().unwrap();
    let hooks = serde_json::json!([{
        "event": "UserPromptSubmit",
        "type": "prompt",
        "prompt": "may this run? $ARGUMENTS",
    }]);

    let api = CountingApi::answering_hooks_with("{\"action\":\"stop\"}");
    let mut repl = ReplLoop::with_engine(
        Box::new(api.clone()),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_hooks(Some(hooks));
    repl.apply_cli_config();

    repl.run_headless("Hello").await.unwrap();

    assert_eq!(
        api.turn_requests(),
        0,
        "a prompt hook that refused was ignored and the turn ran anyway"
    );
}

/// And an answer of `continue` lets it through — which is what tells the
/// test above apart from "the hook never ran".
#[tokio::test]
async fn a_prompt_hook_answering_continue_lets_the_turn_run() {
    let temp = tempfile::tempdir().unwrap();
    let hooks = serde_json::json!([{
        "event": "UserPromptSubmit",
        "type": "prompt",
        "prompt": "may this run? $ARGUMENTS",
    }]);

    let api = CountingApi::answering_hooks_with("{\"action\":\"continue\"}");
    let mut repl = ReplLoop::with_engine(
        Box::new(api.clone()),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_hooks(Some(hooks));
    repl.apply_cli_config();

    repl.run_headless("Hello").await.unwrap();

    assert_eq!(api.turn_requests(), 1);
}

/// The hook is told which prompt it is gating. It used to be handed
/// `custom_system_prompt`, which is almost always empty.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK keeps a PATH-mutating test out for the whole run; held across the await on purpose.
async fn the_prompt_hook_is_given_the_prompt() {
    // The hook runs through `sh` from PATH; a concurrent test that
    // temporarily replaces PATH would break it.
    let _guard = crate::ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = tempfile::tempdir().unwrap();
    let seen = temp.path().join("seen.json");
    let hooks = serde_json::json!([{
        "event": "UserPromptSubmit",
        "cwd": temp.path().to_string_lossy(),
        "command": platform_hook_command(
            &format!("cat > {}; echo '{{}}'", seen.display()),
            &format!("more > \"{}\" & echo {{}}", seen.display()),
        ),
    }]);

    let mut repl = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_hooks(Some(hooks));
    repl.apply_cli_config();

    repl.run_headless("Hello there").await.unwrap();

    let input = std::fs::read_to_string(&seen).expect("the hook wrote its input");
    assert!(
        input.contains("Hello there"),
        "the hook was not told the prompt it is gating: {input}"
    );
}

/// The protocol is what a host outside the process reads, so the mapping
/// from engine events has to be exactly one frame per thing it cares
/// about — and nothing for this process's own dialogs.
#[test]
fn engine_events_map_to_the_protocol_frames_a_host_reads() {
    use codape_events::ProtocolMessage;

    let delta = protocol_frame(&EngineEvent::TextDelta("hello".into()), "s1", false);
    let Some(ProtocolMessage::StreamEvent(frame)) = delta else {
        panic!("a text delta should be a stream_event frame");
    };
    assert_eq!(frame.session_id, "s1");
    assert_eq!(frame.event["delta"]["text"], "hello");

    let start = protocol_frame(
        &EngineEvent::ToolCallStart {
            id: "call_1".into(),
            name: "Read".into(),
            summary: "Reading src/lib.rs".into(),
            input: None,
        },
        "s1",
        false,
    );
    let Some(ProtocolMessage::Assistant(frame)) = start else {
        panic!("a tool call start should be an assistant frame");
    };
    assert_eq!(frame.message.content[0]["type"], "tool_use");
    assert_eq!(frame.message.content[0]["name"], "Read");

    let end = protocol_frame(
        &EngineEvent::ToolCallEnd {
            id: "call_1".into(),
            result: ToolResult {
                tool_call_id: "call_1".into(),
                output: "file contents".into(),
                is_error: false,
                images: Vec::new(),
            },
        },
        "s1",
        false,
    );
    let Some(ProtocolMessage::User(frame)) = end else {
        panic!("a tool result is a user-side message in the protocol");
    };
    assert_eq!(frame.message.content[0]["type"], "tool_result");

    let boundary = protocol_frame(&EngineEvent::CompactBoundary, "s1", false);
    let Some(ProtocolMessage::System(frame)) = boundary else {
        panic!("a compact boundary should be a system frame");
    };
    assert_eq!(frame.subtype, "compact_boundary");

    let mod_ui = protocol_frame(
        &EngineEvent::ModUi(vec![codape_core::ui_protocol::UiElement::Button {
            label: "Retry".into(),
            id: "retry".into(),
        }]),
        "s1",
        false,
    );
    let Some(ProtocolMessage::System(frame)) = mod_ui else {
        panic!("mod UI should be a system frame");
    };
    assert_eq!(frame.subtype, "mod_ui");
    assert_eq!(frame.data["elements"][0]["id"], "retry");

    // A panel is a different subtype on purpose: a host applies it to a
    // slot it holds instead of appending it to the transcript.
    let mod_panel = protocol_frame(
        &EngineEvent::ModPanel(vec![codape_core::ui_protocol::ModPanelUpdate::Clear {
            slot: "build".into(),
        }]),
        "s1",
        false,
    );
    let Some(ProtocolMessage::System(frame)) = mod_panel else {
        panic!("a mod panel should be a system frame");
    };
    assert_eq!(frame.subtype, "mod_panel");
    assert_eq!(frame.data["updates"][0]["op"], "clear");
    assert_eq!(frame.data["updates"][0]["slot"], "build");
}

/// A shared buffer the sink can write into while the test holds the other
/// end, so a turn's stream can be read back.
#[derive(Clone, Default)]
struct SharedBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SharedBuffer {
    fn lines(&self) -> Vec<String> {
        let bytes = self.0.lock().unwrap().clone();
        String::from_utf8_lossy(&bytes)
            .lines()
            .map(ToString::to_string)
            .collect()
    }
}

/// The whole point of the format: a host reads one JSON object per line,
/// and gets exactly one `result` telling it the turn is over.
#[tokio::test]
async fn a_headless_turn_writes_one_line_per_frame_and_one_result() {
    let temp = tempfile::tempdir().unwrap();
    let buffer = SharedBuffer::default();
    let mut repl = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_protocol_sink(Some(codape_events::MessageSink::new(
        Box::new(buffer.clone()) as Box<dyn std::io::Write + Send + Sync>,
    )));

    repl.run_headless("Hello").await.unwrap();

    let lines = buffer.lines();
    assert!(!lines.is_empty(), "the turn wrote nothing to the stream");

    let mut results = 0;
    for line in &lines {
        let parsed: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("every line must be one JSON object, got {line:?}: {e}"));
        if parsed["type"] == "result" {
            results += 1;
            assert!(parsed["subtype"].is_string(), "a result carries a subtype");
        }
    }
    assert_eq!(results, 1, "a turn must close with exactly one result");
}

/// A signal that ends a headless turn still closes the stream.
///
/// The process-wide handler used to `exit` immediately, so the last frame
/// of a killed run was whatever the model had just emitted and the closing
/// `result` never appeared. A supervisor reading that stream cannot tell a
/// timeout from a crash — `play-zork` in the twelfth terminal-bench batch
/// and `polyglot-rust-c` in the ninth both ended that way.
#[test]
fn an_interrupted_turn_writes_the_result_frame_the_turn_never_reached() {
    let buffer = SharedBuffer::default();
    let mut sink: Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>> =
        Some(codape_events::MessageSink::new(
            Box::new(buffer.clone()) as Box<dyn std::io::Write + Send + Sync>
        ));
    // A session already three turns in: the counter's absolute value is 3
    // and this turn starts there, so the frame must report 0 for *this*
    // turn rather than echoing the session's total. That distinction is
    // what a literal `1` never got right.
    let counter = codape_core::engine::TurnCounter::testing_at(3);
    let before = counter.value();

    write_interrupted_result(
        &mut sink,
        "session-1",
        std::time::Duration::from_millis(42),
        &counter,
        before,
        None,
        "SIGTERM ended the run before the turn finished",
    );

    let lines = buffer.lines();
    assert_eq!(lines.len(), 1, "the interrupted turn wrote {lines:?}");
    let parsed: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(parsed["type"], "result");
    assert_eq!(
        parsed["subtype"],
        codape_events::protocol::result_subtype::INTERRUPTED
    );
    assert_eq!(parsed["is_error"], true);
    assert_eq!(parsed["session_id"], "session-1");
    assert_eq!(parsed["duration_ms"], 42);
    assert_eq!(
        parsed["num_turns"], 0,
        "the interrupted run's turns are what it consumed, not the session total: {parsed}"
    );
    assert_eq!(
        parsed["error"],
        "SIGTERM ended the run before the turn finished"
    );
}

/// A turn cut short still reports what it spent.
///
/// The first paid terminal-bench run ended on its 1800 s timeout with 42
/// model turns and `duration_ms: 1800610`, and its `result` frame carried
/// no `usage`, no `model_ms` and no `tool_ms` — so the runner printed
/// `tokens: unavailable` and `model=0.0s tools=0.0s` for the one run that
/// most needed a cost figure. The engine had been `take()`n into the turn
/// task before the SIGTERM branch read it, so the branch always got
/// `None`.
///
/// Asserting the keys are *present* is the whole point: the bug produced a
/// frame that was valid, just silently empty, and a test that only checked
/// for a parseable frame passed before and after.
#[test]
fn an_interrupted_turn_reports_what_it_spent() {
    use codape_core::types::{ModelId, UsageSummary};

    let tracker = codape_core::cost::SharedCostTracker::new(codape_core::cost::CostTracker::new());
    // One request answered and one tool batch run, exactly the state a
    // turn in flight holds: `record_usage` lands in the session totals,
    // and the two `record_*_time` calls land in the *current turn*, which
    // no `end_turn` has moved into history.
    tracker.record_usage(
        &UsageSummary {
            input_tokens: 1200,
            output_tokens: 340,
            ..Default::default()
        },
        &ModelId("deepseek/deepseek-v4.1-flash".into()),
    );
    tracker.record_model_time(std::time::Duration::from_secs(11));
    tracker.record_tool_time(std::time::Duration::from_secs(4));

    let buffer = SharedBuffer::default();
    let mut sink: Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>> =
        Some(codape_events::MessageSink::new(
            Box::new(buffer.clone()) as Box<dyn std::io::Write + Send + Sync>
        ));

    write_interrupted_result(
        &mut sink,
        "session-1",
        std::time::Duration::from_millis(42),
        &codape_core::engine::TurnCounter::testing_at(3),
        0,
        Some(&tracker),
        "SIGTERM ended the run before the turn finished",
    );

    let lines = buffer.lines();
    assert_eq!(lines.len(), 1, "the interrupted turn wrote {lines:?}");
    let parsed: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(
        parsed["usage"]["input_tokens"], 1200,
        "the interrupted frame carries what the provider billed: {parsed}"
    );
    assert_eq!(parsed["usage"]["output_tokens"], 340, "{parsed}");
    assert_eq!(
        parsed["model_ms"], 11_000,
        "the turn in progress has no history entry, so `timing_since` alone \
         reports 0 here: {parsed}"
    );
    assert_eq!(parsed["tool_ms"], 4_000, "{parsed}");
}

/// A turn that died before handing its engine back still reports what it spent.
///
/// `engine_rx` yielding `None` means the turn task is gone — a panic
/// inside `submit_streaming`, most plausibly. That branch wrote its closing
/// frame with a literal `1` for `num_turns` and no accounting at all, which
/// is the same defect the SIGTERM branch had, in the one other place a turn
/// can end early. A run that panicked on its thirtieth model call reported
/// one turn and zero cost, so the most expensive failure was the one that
/// looked cheapest.
///
/// The turn counter and the cost tracker both outlive the task, which is
/// why this frame can be honest even though the engine cannot be read.
/// `turns_before` is deliberately nonzero: a fresh turn starts at 0, and a
/// frame that reported `turns_before` instead of the difference would agree
/// with the expected value by accident.
#[test]
fn the_frame_for_a_lost_engine_reports_turns_and_spend() {
    use codape_core::types::{ModelId, UsageSummary};

    let tracker = codape_core::cost::SharedCostTracker::new(codape_core::cost::CostTracker::new());
    tracker.record_usage(
        &UsageSummary {
            input_tokens: 900,
            output_tokens: 210,
            ..Default::default()
        },
        &ModelId("deepseek/deepseek-v4.1-flash".into()),
    );
    tracker.record_model_time(std::time::Duration::from_secs(7));
    tracker.record_tool_time(std::time::Duration::from_secs(2));

    let frame = unfinished_result_frame(
        "session-1",
        codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
        std::time::Duration::from_millis(500),
        &codape_core::engine::TurnCounter::testing_at(4),
        0,
        Some(&tracker),
        "the query task ended without returning its engine",
    );

    let parsed = serde_json::to_value(&frame).unwrap();
    assert_eq!(
        parsed["num_turns"], 4,
        "the turns the run consumed are what it reports: {parsed}"
    );
    assert_eq!(parsed["duration_ms"], 500, "{parsed}");
    assert_eq!(
        parsed["usage"]["input_tokens"], 900,
        "a turn that never returned its engine still spent what the provider \
         billed: {parsed}"
    );
    assert_eq!(parsed["usage"]["output_tokens"], 210, "{parsed}");
    assert_eq!(parsed["model_ms"], 7_000, "{parsed}");
    assert_eq!(parsed["tool_ms"], 2_000, "{parsed}");
    assert_eq!(
        parsed["error"], "the query task ended without returning its engine",
        "{parsed}"
    );
}

#[test]
fn control_response_lines_map_to_confirmation_responses() {
    let allow = r#"{"type":"control_response","response":{"subtype":"success","request_id":"r1","response":{"behavior":"allow","message":"ok"}}}"#;
    let deny = r#"{"type":"control_response","response":{"subtype":"success","request_id":"r2","response":{"behavior":"deny","message":"no"}}}"#;
    let session = r#"{"type":"control_response","response":{"subtype":"success","request_id":"r3","response":{"behavior":"allow","message":"always","allow_session":true}}}"#;
    let error = r#"{"type":"control_response","response":{"subtype":"error","request_id":"r4","error":"unsupported"}}"#;

    assert_eq!(
        control_response_from_line(allow, false),
        Some(("r1".to_string(), ConfirmationResponse::Approved))
    );
    assert_eq!(
        control_response_from_line(deny, true),
        Some(("r2".to_string(), ConfirmationResponse::Denied))
    );
    assert_eq!(
        control_response_from_line(session, true),
        Some(("r3".to_string(), ConfirmationResponse::ApproveSession)),
        "a request that offered a session answer may receive one"
    );
    assert_eq!(
        control_response_from_line(session, false),
        Some(("r3".to_string(), ConfirmationResponse::Approved)),
        "a session answer must not widen a request that did not offer it"
    );
    assert_eq!(
        control_response_from_line(error, false),
        Some(("r4".to_string(), ConfirmationResponse::Denied)),
        "an unusable answer fails closed"
    );
}

#[test]
fn lines_that_are_not_control_responses_are_ignored() {
    assert_eq!(control_response_from_line("not json", false), None);
    // A normal protocol frame is not an answer.
    assert_eq!(
        control_response_from_line(
            &protocol_frame(&EngineEvent::TextDelta("hi".into()), "s1", false)
                .unwrap()
                .to_line(),
            false,
        ),
        None
    );
    // A response without a decision is unusable.
    assert_eq!(
        control_response_from_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"r"}}"#,
            false
        ),
        None
    );
}

/// The producer half of the channel is off unless the host explicitly
/// enabled it; the CLI gate is what decides that.
#[test]
fn headless_permission_control_is_off_by_default() {
    let repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    assert!(!repl.headless_permission_control());
}

/// `--verbose-tool-input` puts the model's own arguments in the frame;
/// without it the frame keeps the activity summary.
/// The derivation behind `--surface`: identity from the host, capabilities from the
/// run. The E2E proves it reaches a mod; this pins the table without a binary.
#[test]
fn a_headless_surface_takes_its_id_from_the_host_and_its_capabilities_from_the_run() {
    let stream_json = ReplLoop::headless_surface(Some("ide"), true);
    assert_eq!(stream_json.id.as_str(), "ide");
    assert!(
        stream_json.capabilities.interactive,
        "a press has a channel"
    );
    assert!(!stream_json.capabilities.mouse);
    assert!(!stream_json.capabilities.images);

    let text_only = ReplLoop::headless_surface(None, false);
    assert_eq!(
        text_only.id.as_str(),
        codape_core::surface::SurfaceId::TERMINAL,
        "an undeclared headless run keeps its own name"
    );
    assert!(
        !text_only.capabilities.interactive,
        "no control line means no affordance promised"
    );

    // A custom name is a legitimate answer: the id is a name, not an enum.
    assert_eq!(
        ReplLoop::headless_surface(Some("my-app"), true).id.as_str(),
        "my-app"
    );
    // And an id that skipped the parser falls back rather than panicking.
    let fallback = ReplLoop::headless_surface(Some("Web App"), false);
    assert_eq!(
        fallback.id.as_str(),
        codape_core::surface::SurfaceId::TERMINAL
    );
    assert!(!fallback.capabilities.interactive);
}

#[test]
fn verbose_tool_input_replaces_the_summary_with_the_call() {
    use codape_events::ProtocolMessage;

    let event = EngineEvent::ToolCallStart {
        id: "call_1".into(),
        name: "Bash".into(),
        summary: "Running a command".into(),
        input: Some(serde_json::json!({ "command": "cargo test" })),
    };
    let quiet = protocol_frame(&event, "s1", false).expect("a start is a frame");
    let ProtocolMessage::Assistant(frame) = quiet else {
        panic!("a tool call start should be an assistant frame");
    };
    assert_eq!(
        frame.message.content[0]["input"]["summary"],
        "Running a command"
    );
    assert!(frame.message.content[0]["input"].get("command").is_none());

    let loud = protocol_frame(&event, "s1", true).expect("a start is a frame");
    let ProtocolMessage::Assistant(frame) = loud else {
        panic!("a tool call start should be an assistant frame");
    };
    assert_eq!(frame.message.content[0]["input"]["command"], "cargo test");
    assert!(frame.message.content[0]["input"].get("summary").is_none());
}

/// A start whose producer had no input (a comment or a replayed event)
/// still renders: the summary is the fallback under both settings.
#[test]
fn a_start_without_input_falls_back_to_its_summary() {
    use codape_events::ProtocolMessage;

    let event = EngineEvent::ToolCallStart {
        id: "call_1".into(),
        name: "Read".into(),
        summary: "Reading src/lib.rs".into(),
        input: None,
    };
    let ProtocolMessage::Assistant(frame) =
        protocol_frame(&event, "s1", true).expect("a start is a frame")
    else {
        panic!("a tool call start should be an assistant frame");
    };
    assert_eq!(
        frame.message.content[0]["input"]["summary"],
        "Reading src/lib.rs"
    );
}

/// A dialog this process asks a person is not something a host can act on,
/// so it is not in the stream.
#[test]
fn process_local_events_are_not_protocol_frames() {
    assert!(protocol_frame(&EngineEvent::SessionEnd, "s1", false).is_none());
    assert!(
        protocol_frame(
            &EngineEvent::PermissionRequest {
                id: "p1".into(),
                tool: "Bash".into(),
                args: serde_json::json!({}),
            },
            "s1",
            false,
        )
        .is_none()
    );
}

/// Every way a person can say "stop" runs the same sequence: interrupt the
/// engine, drop the TUI's side of the turn, and say on the message that it
/// was cut short.
#[tokio::test]
async fn stopping_a_running_query_asks_the_engine_and_closes_the_ui() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    let handle = codape_core::engine::InterruptHandle::default();
    repl.host.running_query = Some(handle.clone());

    let mut ui_state = codape_ui::state::UiState::new();
    ui_state.messages.push(codape_ui::message_list::Message {
        role: codape_ui::message_list::MessageRole::Assistant,
        content: "answering…".into(),
        tool_name: None,
        streaming: true,
        folded: false,
        image: None,
    });
    let mut thinking = true;
    let mut phase = InteractivePhase::Thinking;
    let mut query_done = None;
    let mut elicit = None;
    let mut tui_elicit = None;

    repl.stop_running_query(
        &mut ui_state,
        &mut thinking,
        &mut phase,
        &mut query_done,
        &mut elicit,
        &mut tui_elicit,
        " (interrupted)",
    );

    assert!(handle.is_interrupted(), "the engine was never told to stop");
    assert!(!thinking, "the UI still thinks a query is running");
    assert!(repl.host.running_query.is_none());
    assert!(matches!(phase, InteractivePhase::Idle));
    let last = ui_state.messages.messages.last().unwrap();
    assert!(
        last.content.contains("(interrupted)"),
        "the message does not say it was cut short: {}",
        last.content
    );
    assert!(!last.streaming);
}

/// A permission prompt asks about the call, so it keeps the call's own
/// sentence: unlike the footer, the reader here has to recognise which
/// request they are approving.
#[test]
fn permission_activity_labels_are_user_facing() {
    assert_eq!(
        permission_activity_label(&ToolCall::summarize_activity(
            "Bash",
            &serde_json::json!({"command": "cargo test -p codape-cli"})
        )),
        "Waiting for permission: Running cargo test -p codape-cli..."
    );
    assert_eq!(permission_activity_label(""), "Waiting for permission...");
}

/// Every sub-agent lifecycle event that means something to a person shows
/// up on screen; the agent's own text does not, because the Agent tool's
/// result already carries it.
#[test]
fn sub_agent_events_reach_the_activity_log() {
    let mut ui_state = codape_ui::state::UiState::new();

    apply_agent_event(
        &mut ui_state,
        "agent-1234-uuid",
        &AgentLifecycleEvent::Started,
    );
    assert_eq!(
        ui_state.activity_log.last().map(String::as_str),
        Some("Sub-agent agent-12 started")
    );
    assert!(
        ui_state
            .notifications
            .latest()
            .is_some_and(|note| note.message.contains("started"))
    );

    apply_agent_event(
        &mut ui_state,
        "agent-1234-uuid",
        &AgentLifecycleEvent::Completed {
            summary: "did the thing".into(),
        },
    );
    assert!(
        ui_state
            .notifications
            .latest()
            .is_some_and(|note| note.message.contains("did the thing")),
        "the completion summary should reach the notification"
    );

    apply_agent_event(
        &mut ui_state,
        "agent-1234-uuid",
        &AgentLifecycleEvent::Failed {
            error: "it broke".into(),
        },
    );
    let latest = ui_state.notifications.latest().unwrap();
    assert!(latest.message.contains("it broke"), "{}", latest.message);
    assert_eq!(
        latest.kind,
        codape_ui::notification_center::NotificationKind::Error
    );

    // Text belongs to the Agent tool's result, not the main transcript.
    let rows = ui_state.activity_log.len();
    let notes = ui_state.notifications.active().len();
    apply_agent_event(
        &mut ui_state,
        "agent-1234-uuid",
        &AgentLifecycleEvent::TextDelta("streaming".into()),
    );
    assert_eq!(ui_state.activity_log.len(), rows);
    assert_eq!(ui_state.notifications.active().len(), notes);
}

#[tokio::test]
async fn agent_tool_runs_a_real_subagent_with_parent_tools_and_cwd() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("note.txt"), "needle-from-child").unwrap();
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "needle-from-child",
    };
    let mut repl = ReplLoop::with_engine(
        Box::new(api),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    let dispatcher = repl.host.agents.dispatcher.take().unwrap();
    let manager = repl.host.agents.manager.take().unwrap();

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        dispatcher.execute(
            "parent_agent_call",
            "Agent",
            &serde_json::json!({
                "description": "read a local note",
                "prompt": "Read note.txt and report its contents"
            }),
        ),
    )
    .await
    .expect("sub-agent did not complete");

    assert!(
        !outcome.result.is_error,
        "agent tool failed: {}",
        outcome.result.output
    );
    let payload: serde_json::Value = serde_json::from_str(&outcome.result.output).unwrap();
    assert_eq!(payload["status"], "Completed");
    assert_eq!(payload["output"], "sub-agent read the file");
    let output_file = payload["output_file"].as_str().unwrap();
    assert!(
        std::path::Path::new(output_file).is_file(),
        "missing sub-agent output: {output_file}"
    );

    let manager = manager.lock().await;
    assert_eq!(manager.list_agents().len(), 1);
    assert_eq!(
        manager.list_agents()[0].status(),
        codape_agents::AgentStatus::Completed
    );
    drop(manager);

    let mut saw_started = false;
    let mut saw_completed = false;
    while let Ok(event) = repl.host.session.event_rx.as_mut().unwrap().try_recv() {
        if let EngineEvent::AgentEvent { event, .. } = event {
            match event {
                codape_core::types::AgentLifecycleEvent::Started => saw_started = true,
                codape_core::types::AgentLifecycleEvent::Completed { .. } => {
                    saw_completed = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_started, "missing sub-agent start event");
    assert!(saw_completed, "missing sub-agent completion event");
}

/// `--worktree` creates a worktree and moves the session into it. It used
/// to record the *current* directory as the active worktree, so the flag
/// told the session it was isolated while it went on editing the person's
/// own checkout.
#[tokio::test]
async fn worktree_mode_creates_a_worktree_and_runs_there() {
    // `git` is resolved through PATH, which other tests replace while
    // they hold `ENV_LOCK`.
    let _guard = crate::ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let repo = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec!["commit", "--quiet", "--allow-empty", "-m", "init"],
    ] {
        let status = codape_core::git_hardening::git_command()
            .args(&args)
            .current_dir(repo.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(status.status.success(), "{args:?} failed");
    }

    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(
        Box::new(api),
        repo.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_worktree(true);

    // The base comes from the session's cwd, not the process's: this is
    // the `--directory /repo --worktree` case, and the test process is not
    // in the repo.
    let before = repl.host.agents.dispatcher.as_ref().unwrap().cwd();
    repl.enter_worktree_mode();

    let session = repl.host.session.engine.as_ref().unwrap().session().clone();
    let active = session
        .active_worktree
        .expect("--worktree recorded no worktree");
    assert_ne!(
        active.path, before,
        "the session was pointed at the original checkout"
    );
    assert!(
        active.path.is_dir(),
        "the recorded worktree is not a directory: {}",
        active.path.display()
    );
    assert!(
        active.path.join(".git").exists(),
        "the recorded path is not a worktree: {}",
        active.path.display()
    );
    assert_eq!(
        repl.host.agents.dispatcher.as_ref().unwrap().cwd(),
        active.path,
        "the tools still run in the original checkout"
    );
    assert_eq!(
        session.cwd, active.path,
        "the engine still tells the model to work in the original checkout"
    );
    assert_eq!(
        repl.host.cwd,
        active.path.to_string_lossy(),
        "the loop's cwd was not moved"
    );
}

/// Compaction's transcript backup needs a directory. The CLI was already
/// writing transcripts under `<cwd>/.codape/transcripts`, but the engine
/// never learned that path, so `--no-session-persistence` was not the only
/// reason the backup could be skipped.
#[tokio::test]
async fn apply_cli_config_gives_the_engine_the_transcript_directory() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_string_lossy().into_owned();
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(Box::new(api), cwd.clone(), ModelId::sonnet());

    repl.apply_cli_config();
    let expected = codape_session::session_resume::transcript_dir(&cwd);
    assert_eq!(
        repl.host.session.engine.as_ref().unwrap().transcript_path(),
        Some(expected.as_path()),
        "the engine was not told where transcripts live"
    );

    repl.with_no_persistence(true);
    repl.apply_cli_config();
    assert!(
        repl.host
            .session
            .engine
            .as_ref()
            .unwrap()
            .transcript_path()
            .is_none(),
        "--no-session-persistence must also disable the engine's backup"
    );
}

/// `--add-dir` has to reach the sandbox, or the flag grants a listing the
/// tools then refuse to act on.
#[tokio::test]
async fn apply_cli_config_turns_add_dir_into_a_sandbox_grant() {
    let project = tempfile::tempdir().unwrap();
    let added = tempfile::tempdir().unwrap();
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(
        Box::new(api),
        project.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_add_dir(vec![added.path().to_string_lossy().into_owned()]);

    repl.apply_cli_config();

    let canonical = std::fs::canonicalize(added.path()).unwrap();
    assert_eq!(
        repl.host.extra_sandbox_roots.read().as_slice(),
        std::slice::from_ref(&canonical),
        "the added directory is not in the shared root list"
    );
    let dispatcher = repl.host.agents.dispatcher.as_ref().expect("dispatcher");
    assert_eq!(
        dispatcher.extra_sandbox_roots(),
        vec![canonical],
        "the dispatcher did not receive the grant"
    );
}

#[test]
fn resolved_agent_sets_prompt_and_tools_unless_flags_win() {
    use crate::agent_selection::ResolvedAgent;

    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.apply_resolved_agent(ResolvedAgent {
        name: "reviewer".into(),
        system_prompt: "You review code.".into(),
        allowed_tools: vec!["Read".into(), "Grep".into()],
        model: None,
        max_tokens: None,
    });
    assert_eq!(
        repl.host.session.effects.override_system_prompt.as_deref(),
        Some("You review code.")
    );
    assert_eq!(
        repl.host.session.effects.allowed_tools_override,
        Some(vec!["Read".into(), "Grep".into()])
    );

    // Explicit CLI flags are more specific than the agent file.
    repl.host.session.effects.override_system_prompt = Some("explicit prompt".into());
    repl.host.session.effects.allowed_tools_override = Some(vec!["Bash".into()]);
    repl.apply_resolved_agent(ResolvedAgent {
        name: "reviewer".into(),
        system_prompt: "You review code.".into(),
        allowed_tools: vec!["Read".into()],
        model: None,
        max_tokens: None,
    });
    assert_eq!(
        repl.host.session.effects.override_system_prompt.as_deref(),
        Some("explicit prompt")
    );
    assert_eq!(
        repl.host.session.effects.allowed_tools_override,
        Some(vec!["Bash".into()])
    );

    // An explicitly empty whitelist denies every tool; the agent file
    // must not silently re-grant its own list.
    repl.host.session.effects.allowed_tools_override = Some(Vec::new());
    repl.apply_resolved_agent(ResolvedAgent {
        name: "reviewer".into(),
        system_prompt: "You review code.".into(),
        allowed_tools: vec!["Read".into()],
        model: None,
        max_tokens: None,
    });
    assert_eq!(
        repl.host.session.effects.allowed_tools_override,
        Some(Vec::new())
    );
}

fn custom_agent(
    model: Option<&str>,
    max_tokens: Option<u32>,
) -> crate::agent_selection::ResolvedAgent {
    crate::agent_selection::ResolvedAgent {
        name: "reviewer".into(),
        system_prompt: "You review code.".into(),
        allowed_tools: vec!["Read".into()],
        model: model.map(ToString::to_string),
        max_tokens,
    }
}

#[test]
fn resolved_agent_model_and_max_tokens_apply_unless_cli_model_wins() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.apply_resolved_agent(custom_agent(Some("agent-model"), Some(2048)));
    assert_eq!(repl.host.model.current.0, "agent-model");
    assert_eq!(repl.host.model.max_tokens, 2048);

    // `--model` is more specific than the agent file.
    let cli_model = ModelId::sonnet();
    let mut explicit = ReplLoop::new("/tmp".into(), cli_model.clone());
    explicit.with_explicit_model_override(true);
    explicit.apply_resolved_agent(custom_agent(Some("agent-model"), Some(2048)));
    assert_eq!(explicit.host.model.current, cli_model);
    assert_eq!(
        explicit.host.model.max_tokens, 2048,
        "there is no CLI max-token override; the definition still applies"
    );
}

#[tokio::test]
async fn resolved_agent_settings_reach_the_session_engine() {
    let temp = tempfile::tempdir().unwrap();
    let mut repl = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );

    repl.apply_resolved_agent(custom_agent(Some("agent-model"), Some(2048)));

    let engine = repl.host.session.engine.as_ref().expect("engine is wired");
    assert_eq!(engine.model().0, "agent-model");
    assert_eq!(engine.max_tokens(), 2048);
}

#[tokio::test]
async fn teammate_events_reach_the_session_event_channel() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_string_lossy().into_owned();
    let mut repl =
        ReplLoop::with_engine(Box::new(CountingApi::new()), cwd.clone(), ModelId::sonnet());
    let manager = Arc::clone(
        repl.host
            .agents
            .manager
            .as_ref()
            .expect("with_engine installs an agent manager"),
    );

    let agent_id = {
        let mut mgr = manager.lock().await;
        let instance = mgr
            .spawn_agent(
                codape_agents::AgentType::GeneralPurpose,
                "wait for work",
                codape_agents::SpawnOptions::default(),
                "sess_teammate",
                &cwd,
                0,
            )
            .await
            .unwrap();
        let agent_id = instance.task_handle.id.clone();
        mgr.mark_idle(&agent_id, "waiting for work").await.unwrap();
        drop(mgr);
        agent_id
    };

    let mut saw_idle = false;
    while let Ok(event) = repl.host.session.event_rx.as_mut().unwrap().try_recv() {
        if let EngineEvent::AgentEvent {
            agent_id: seen,
            event: AgentLifecycleEvent::Idle { reason },
        } = event
        {
            assert_eq!(seen, agent_id);
            assert_eq!(reason, "waiting for work");
            saw_idle = true;
        }
    }
    assert!(
        saw_idle,
        "the teammate callback never reached the engine event channel"
    );
}

#[test]
fn teammate_events_map_onto_engine_lifecycle_events() {
    let (agent_id, lifecycle) = teammate_event_to_lifecycle(&TeammateEvent::TaskCompleted {
        agent_id: "agent-7".into(),
        subject: "review".into(),
        summary: "done".into(),
    });
    assert_eq!(agent_id, "agent-7");
    assert_eq!(
        lifecycle,
        AgentLifecycleEvent::Completed {
            summary: "review: done".into()
        }
    );

    let (agent_id, lifecycle) = teammate_event_to_lifecycle(&TeammateEvent::Idle {
        agent_id: "agent-8".into(),
        reason: "no work".into(),
    });
    assert_eq!(agent_id, "agent-8");
    assert_eq!(
        lifecycle,
        AgentLifecycleEvent::Idle {
            reason: "no work".into()
        }
    );
}

#[tokio::test]
async fn build_submit_options_refreshes_the_parent_context_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(
        Box::new(api),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );

    let mut session = repl.host.session.engine.as_ref().unwrap().session().clone();
    session.messages.push(Message::user("earlier turn"));
    repl.host
        .session
        .engine
        .as_mut()
        .unwrap()
        .set_session(session);

    let expected_model = repl.host.model.current.0.clone();
    let options = repl.host.build_submit_options();
    let expected_prompt = options.custom_system_prompt.unwrap_or_default();
    let snapshot = repl
        .host
        .agents
        .parent_snapshot
        .lock()
        .unwrap()
        .clone()
        .expect("build_submit_options did not refresh the parent snapshot");

    assert_eq!(
        snapshot.messages.len(),
        1,
        "parent messages were not captured"
    );
    assert_eq!(snapshot.messages[0]["role"], "User");
    assert_eq!(snapshot.model, expected_model);
    assert_eq!(snapshot.system_prompt, expected_prompt);
    assert!(
        snapshot.tool_names.iter().any(|name| name == "Read"),
        "the snapshot did not capture the advertised tools: {:?}",
        snapshot.tool_names
    );
    assert!(snapshot.has_prefix());
}

/// A failed `--worktree` must stop a headless run, not fall back to the
/// checkout. The interactive loop reads `running`; `run_headless` reads
/// `setup_error`, which is the only thing that reached this path.
#[tokio::test]
async fn a_failed_worktree_stops_a_headless_run() {
    let not_a_repo = tempfile::tempdir().unwrap();
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(
        Box::new(api),
        not_a_repo.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_worktree(true);
    repl.enter_worktree_mode();

    let error = repl
        .run_headless("hello")
        .await
        .expect_err("a failed worktree did not stop the headless run");
    assert!(
        error.to_string().contains("could not create a worktree"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn the_workflow_tool_is_registered_and_runs_a_script_through_the_session() {
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "needle-from-child",
    };
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("note.txt"), "needle-from-child").unwrap();

    let mut repl = ReplLoop::with_engine(
        Box::new(api),
        temp.path().to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    // Off by default: a workflow spawns agents.
    let dispatcher = repl.host.agents.dispatcher.take().unwrap();
    let tool = dispatcher.registry().get_tool_arc("Workflow").unwrap();
    let refused = tool
        .execute(
            codape_tools::ToolInput {
                call_id: "c".into(),
                name: "Workflow".into(),
                arguments: serde_json::json!({"script": "export const meta = { name: 'a', description: 'b' }"}),
            },
            codape_tools::ToolContext::new(
                codape_tools::ExecutionContext::Normal,
                temp.path(),
            ),
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("not enabled"), "{refused}");
}

#[tokio::test]
async fn artifact_tools_join_the_registry_and_serve_a_real_page() {
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
    let store = tempfile::tempdir().unwrap();
    repl.with_artifact_store_root(store.path().to_path_buf());

    repl.start_artifact_serving().await;
    assert!(
        repl.host.artifacts.server.is_some(),
        "the artifact server did not start"
    );

    let dispatcher = repl.host.agents.dispatcher.take().unwrap();
    let registry = dispatcher.registry();
    for name in [
        "Artifact",
        "ArtifactData",
        "ArtifactComments",
        "ArtifactCheck",
    ] {
        assert!(
            registry.get_tool_arc(name).is_some(),
            "{name} was not registered"
        );
    }

    // Publishing through the registered tool produces a page the server
    // actually answers for.
    let tool = registry.get_tool_arc("Artifact").unwrap();
    let output = tool
        .execute(
            codape_tools::ToolInput {
                call_id: "call_1".into(),
                name: "Artifact".into(),
                arguments: serde_json::json!({
                    "title": "Session report",
                    "files": { "index.html": "<html><body>hello</body></html>" }
                }),
            },
            codape_tools::ToolContext::new(
                codape_tools::ExecutionContext::Normal,
                std::path::Path::new("/tmp"),
            ),
        )
        .await
        .unwrap();

    let url = output
        .output
        .lines()
        .next()
        .unwrap()
        .split('(')
        .nth(1)
        .unwrap()
        .trim_end_matches(')')
        .to_string();
    let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
    assert!(body.contains("hello"), "{body}");

    if let Some(server) = repl.host.artifacts.server.take() {
        server.shutdown().await;
    }
}

#[tokio::test]
async fn headless_starts_artifacts_and_stops_the_server_when_the_turn_ends() {
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
    let store = tempfile::tempdir().unwrap();
    repl.with_artifact_store_root(store.path().to_path_buf());
    let dispatcher = repl
        .host
        .agents
        .dispatcher
        .clone()
        .expect("engine has a dispatcher");

    // A slash command completes a headless turn without an API call.
    let output = repl.run_headless("/status").await.unwrap();
    assert!(output.contains("System Status"));

    for name in [
        "Artifact",
        "ArtifactData",
        "ArtifactComments",
        "ArtifactCheck",
    ] {
        assert!(
            dispatcher.registry().get_tool_arc(name).is_some(),
            "{name} was not registered in headless mode"
        );
    }

    // The server is stopped on exit, and stopping again is harmless.
    assert!(
        repl.host.artifacts.server.is_none(),
        "the artifact server outlived the headless turn"
    );
    repl.stop_artifact_serving().await;
}

#[test]
fn cli_betas_update_the_session_flags_and_capabilities() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_betas(vec![
        "+team_collaboration".into(),
        "-web_browser_tool".into(),
        "voice_mode".into(),
    ]);

    repl.apply_cli_config();

    assert!(
        repl.host.setup_error.is_none(),
        "{:?}",
        repl.host.setup_error
    );
    assert!(repl.feature_flags().team_collaboration);
    assert!(!repl.feature_flags().web_browser_tool);
    assert!(repl.feature_flags().voice_mode);
    assert!(
        repl.capabilities()
            .contains(codape_config::flags::CapabilitySet::TEAM),
        "an enabled beta did not reach the session capability set"
    );
    assert!(
        repl.capabilities()
            .contains(codape_config::flags::CapabilitySet::VOICE)
    );
    assert!(
        !repl
            .capabilities()
            .contains(codape_config::flags::CapabilitySet::WEB_BROWSER)
    );
}

#[tokio::test]
async fn engine_flag_behaviours_install_the_wired_flags() {
    use codape_config::flags::FeatureFlags;

    struct FlagTestApi;

    #[async_trait::async_trait]
    impl ApiClient for FlagTestApi {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> Result<ApiResponse, ApiError> {
            Ok(ApiResponse {
                content: String::new(),
                tool_calls: Vec::new(),
                thinking: None,
                usage: UsageSummary::default(),
                stop_reason: "end_turn".into(),
                server_blocks: Vec::new(),
            })
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            Box::pin(futures::stream::empty())
        }
    }

    fn engine() -> QueryEngine {
        let (tx, _rx) = mpsc::unbounded_channel();
        QueryEngine::new(
            Box::new(FlagTestApi),
            ModelId::sonnet(),
            SessionState::new(std::path::PathBuf::from("/tmp/team-flag-test")),
            PermissionEngine::new(PermissionChecker::new(PermissionMode::BypassPermissions)),
            tx,
        )
    }

    // A real stored team-memory entry is what the flag turns into context.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir =
        std::env::temp_dir().join(format!("codape-team-flag-{}-{unique}", std::process::id()));
    let memory_base = dir.join("memory");
    TeamMemorySyncService::new("default".to_string(), memory_base.join("team"))
        .upsert("architecture", "Use Postgres for durable state")
        .expect("the test writes a team memory");

    let mut off = engine();
    codape_session::engine_factory::apply_engine_flag_behaviours(
        &mut off,
        &FeatureFlags::default(),
        Some(&memory_base),
    );
    assert!(off.team_context().is_none(), "off must install nothing");
    assert!(!off.streaming_tool_execution());
    assert!(!off.tool_use_summaries());
    assert!(!off.server_tools());

    let mut on = engine();
    let flags = FeatureFlags {
        team_collaboration: true,
        streaming_tool_execution: true,
        tool_use_summaries: true,
        server_tools: true,
        ..FeatureFlags::default()
    };
    codape_session::engine_factory::apply_engine_flag_behaviours(
        &mut on,
        &flags,
        Some(&memory_base),
    );
    assert!(on.streaming_tool_execution());
    assert!(on.tool_use_summaries());
    assert!(on.server_tools());
    let context = on
        .team_context()
        .expect("the flag installs a team context")
        .lock()
        .unwrap();
    assert_eq!(context.shared_notes.len(), 1);
    assert_eq!(context.shared_notes[0].title, "architecture");
    assert!(
        context.shared_notes[0]
            .content
            .contains("Use Postgres for durable state")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn strip_agent_hooks_drops_only_agent_entries_from_an_object() {
    let doc = serde_json::json!({"hooks": [
        {"event": "PreToolUse", "type": "command", "command": "true"},
        {"event": "PreToolUse", "type": "agent", "prompt": "verify"},
        {"event": "Stop"}
    ]});
    let (filtered, skipped) = strip_agent_hooks(&doc);
    assert_eq!(skipped, 1, "only the agent entry is removed");
    assert_eq!(filtered["hooks"].as_array().unwrap().len(), 2);
    // The command hook and the type-less (command) hook both survive.
    assert_eq!(filtered["hooks"][0]["type"], "command");
    assert_eq!(filtered["hooks"][1]["event"], "Stop");
}

#[test]
fn strip_agent_hooks_handles_a_bare_array() {
    let doc = serde_json::json!([
        {"event": "PreToolUse", "type": "agent", "prompt": "verify"},
        {"event": "PreToolUse", "type": "command", "command": "true"}
    ]);
    let (filtered, skipped) = strip_agent_hooks(&doc);
    assert_eq!(skipped, 1);
    assert_eq!(filtered.as_array().unwrap().len(), 1);
}

#[test]
fn strip_agent_hooks_leaves_other_shapes_untouched() {
    // A document that is neither a hooks array nor an object with one is
    // not this function's to repair; it is returned as-is so the hooks
    // crate still reports the structural error.
    let doc = serde_json::json!({"not_hooks": true});
    let (filtered, skipped) = strip_agent_hooks(&doc);
    assert_eq!(skipped, 0);
    assert_eq!(filtered, doc);
}

#[test]
fn mods_startup_line_is_built_from_the_load_report() {
    let directory = std::path::Path::new("/tmp/example-mods");
    let report = vec![
        codape_mods::ModInfo {
            name: "a.js".to_string(),
            path: directory.join("a.js"),
            sha256: "a".repeat(64),
            loaded: true,
            errors: Vec::new(),
        },
        codape_mods::ModInfo {
            name: "b.js".to_string(),
            path: directory.join("b.js"),
            sha256: "b".repeat(64),
            loaded: true,
            errors: Vec::new(),
        },
    ];

    let line = mods_startup_line(&report, directory);

    assert_eq!(line.lines().count(), 1, "one startup line: {line}");
    assert!(
        line.contains("mods: 2 loaded from /tmp/example-mods"),
        "{line}"
    );
    assert!(line.contains("a.js=aaaaaaaaaaaa"), "{line}");
    assert!(line.contains("b.js=bbbbbbbbbbbb"), "{line}");
    assert!(line.contains("informational only"), "{line}");
    assert!(line.contains("no signature or trust store"), "{line}");
    assert!(
        line.contains("this code runs because you installed it"),
        "{line}"
    );
}

#[test]
fn mods_startup_line_counts_skipped_mods_and_keeps_long_lists_short() {
    let directory = std::path::Path::new("/tmp/many-mods");
    let report: Vec<codape_mods::ModInfo> = (0..5)
        .map(|index| codape_mods::ModInfo {
            name: format!("m{index}.js"),
            path: directory.join(format!("m{index}.js")),
            sha256: "c".repeat(64),
            loaded: index != 2,
            errors: if index == 2 {
                vec!["register() failed".to_string()]
            } else {
                Vec::new()
            },
        })
        .collect();

    let line = mods_startup_line(&report, directory);

    assert_eq!(line.lines().count(), 1, "one startup line: {line}");
    assert!(line.contains("mods: 4 of 5 loaded"), "{line}");
    assert!(line.contains("skipped: m2.js"), "{line}");
    assert!(
        !line.contains("m0.js=c"),
        "hashes must not be inlined above the limit: {line}"
    );
    assert!(line.contains("informational only"), "{line}");
}

/// The auto-dream manager is built before `--betas` is resolved, so the
/// `auto_dream` flag is applied at startup: with it off there is no
/// manager and `/auto-dream` reports as much.
#[tokio::test]
async fn auto_dream_flag_gates_the_dream_manager() {
    let mut off = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    off.apply_cli_config();
    assert!(
        off.host.memory.auto_dream.is_none(),
        "auto_dream is off by default and must leave no manager behind"
    );
    assert_eq!(
        off.handle_auto_dream_command(&[]),
        "Auto-dream is not initialized."
    );

    let mut on = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    on.with_betas(vec!["+auto_dream".into()]);
    on.apply_cli_config();
    assert!(
        on.host.memory.auto_dream.is_some(),
        "enabling auto_dream must keep the dream manager"
    );
}

/// `coordinator_mode` installs a started `CoordinatorState` on the session
/// engine, so the engine's per-turn phase advance actually runs. Without
/// the flag there is no coordinator and the whole mechanism stays dead.
#[tokio::test]
async fn coordinator_mode_flag_installs_a_coordinator_on_the_engine() {
    let mut off = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    off.apply_cli_config();
    assert!(
        off.host
            .session
            .engine
            .as_ref()
            .expect("engine")
            .coordinator()
            .is_none(),
        "no coordinator is installed while coordinator_mode is off"
    );

    let mut on = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    on.with_betas(vec!["+coordinator_mode".into()]);
    on.apply_cli_config();
    let coordinator = on
        .host
        .session
        .engine
        .as_ref()
        .expect("engine")
        .coordinator()
        .expect("coordinator_mode must install a coordinator");
    assert!(
        coordinator.is_running,
        "the installed coordinator is started"
    );
    assert!(
        coordinator.current_phase.is_first(),
        "a fresh coordinator begins in the first phase"
    );
}

/// `history_snip` reaches the engine's compaction configuration, where it
/// makes compaction prefer the snip strategy as soon as it is warranted.
#[tokio::test]
async fn history_snip_flag_reaches_the_engine_compaction_config() {
    let mut off = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    off.apply_cli_config();
    assert!(
        !off.host
            .session
            .engine
            .as_ref()
            .expect("engine")
            .history_snip(),
        "snip preference is off by default"
    );

    let mut on = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    on.with_betas(vec!["+history_snip".into()]);
    on.apply_cli_config();
    assert!(
        on.host
            .session
            .engine
            .as_ref()
            .expect("engine")
            .history_snip(),
        "history_snip must reach the engine's compaction config"
    );
}

/// `agent_triggers` gates the agent-kind hook path: with it off a
/// configured `agent` hook is dropped before the registry sees it, and the
/// remaining kinds still install.
#[tokio::test]
async fn agent_triggers_flag_gates_agent_hooks() {
    let hooks = serde_json::json!({"hooks": [
        {"event": "PreToolUse", "type": "command", "command": "true"},
        {"event": "PreToolUse", "type": "agent", "prompt": "verify"}
    ]});

    let mut off = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    off.with_hooks(Some(hooks.clone()));
    off.apply_cli_config();
    assert_eq!(
        off.host.hooks.active, 1,
        "the agent hook must be dropped while the flag is off"
    );

    let mut on = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    on.with_hooks(Some(hooks));
    on.with_betas(vec!["+agent_triggers".into()]);
    on.apply_cli_config();
    assert_eq!(
        on.host.hooks.active, 2,
        "both hooks install once the flag is on"
    );
}

/// `--betas` arrives after the tool registry is shared. The Workflow tool
/// has to read the final flag at call/listing time, not at construction.
#[tokio::test]
async fn workflow_tool_is_enabled_by_betas_after_registration() {
    let mut repl = ReplLoop::with_engine(
        Box::new(CountingApi::new()),
        "/tmp".into(),
        ModelId::sonnet(),
    );
    let dispatcher = repl
        .host
        .agents
        .dispatcher
        .clone()
        .expect("engine has a dispatcher");
    let tool = dispatcher
        .registry()
        .get_tool_arc("Workflow")
        .expect("Workflow is registered");

    // The default is off: a workflow spawns agents, so it must not be
    // discoverable without an opt-in.
    assert!(
        !tool.descriptor().is_enabled,
        "the Workflow tool was advertised without --betas"
    );

    repl.with_betas(vec!["+workflow_scripts".into()]);
    repl.apply_cli_config();

    assert!(
        repl.host.setup_error.is_none(),
        "{:?}",
        repl.host.setup_error
    );
    assert!(repl.feature_flags().workflow_scripts);
    assert!(
        tool.descriptor().is_enabled,
        "--betas +workflow_scripts did not reach the already-registered tool"
    );
}

#[test]
fn org_memory_is_only_scoped_when_an_org_id_is_configured() {
    assert_eq!(configured_org_id(None), None);
    assert_eq!(configured_org_id(Some(String::new())), None);
    assert_eq!(configured_org_id(Some("   ".into())), None);
    assert_eq!(
        configured_org_id(Some(" acme-corp ".into())),
        Some("acme-corp".to_string())
    );

    let temp = tempfile::tempdir().unwrap();
    assert!(org_memory_service(temp.path(), None).is_none());

    let service = org_memory_service(temp.path(), Some("acme-corp".into()))
        .expect("a configured org gets a store");
    assert_eq!(service.org_id.as_deref(), Some("acme-corp"));
}

/// Remote-managed settings already carry the org id; the REPL reads the
/// orchestrator's cache rather than asking enterprise users to duplicate
/// it in an environment variable.
#[test]
fn org_id_is_read_from_the_remote_settings_cache_shape() {
    let settings = r#"{
        "settings": { "org_id": "acme-corp", "enforced_model": null },
        "checksum": "abc",
        "fetched_at": "2026-01-01T00:00:00Z"
    }"#;
    assert_eq!(
        org_id_from_remote_settings_json(settings),
        Some("acme-corp".into())
    );

    assert_eq!(
        org_id_from_remote_settings_json(r#"{"settings": {"org_id": "  "}}"#),
        None
    );
    assert_eq!(
        org_id_from_remote_settings_json(r#"{"settings": {}}"#),
        None
    );
    assert_eq!(org_id_from_remote_settings_json("not json"), None);
}

#[test]
fn an_unknown_beta_is_a_setup_error_not_a_silent_drop() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_betas(vec!["+definitely_not_a_flag".into()]);

    repl.apply_cli_config();

    let error = repl
        .host
        .setup_error
        .as_deref()
        .expect("an unknown beta must stop startup");
    assert!(error.contains("--betas"), "{error}");
    assert!(error.contains("definitely_not_a_flag"), "{error}");
    assert!(!repl.host.running);
}

#[test]
fn fetched_pr_context_is_added_to_the_session_context() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_pr_context(Some("<pr_context>the PR</pr_context>".into()));

    repl.apply_cli_config();

    assert!(
        repl.host
            .session
            .effects
            .extra_context
            .iter()
            .any(|context| context.contains("the PR")),
        "the fetched PR block never reached the session context"
    );
}

#[tokio::test]
async fn mcp_tools_join_the_registry_the_model_dispatches_through() {
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());

    let manager = Arc::new(codape_mcp::manager::McpManager::new());
    manager.register_tool(codape_mcp::proxy::McpToolInfo {
        server: "mock".into(),
        name: "ping".into(),
        description: "Ping the mock server".into(),
        input_schema: serde_json::json!({"type": "object"}),
    });

    repl.with_mcp_manager(Arc::clone(&manager));

    let dispatcher = repl.host.agents.dispatcher.take().unwrap();
    let registry = dispatcher.registry();
    assert!(
        registry.get_tool_arc("mcp__mock__ping").is_some(),
        "MCP tool did not reach the registry the model dispatches through"
    );
    // `Read` is a baseline tool on every platform; the shell is `Bash` on
    // Unix and `PowerShell` on Windows, so it must not be named here.
    assert!(
        registry.get_tool_arc("Read").is_some(),
        "built-in tools disappeared"
    );
}

/// `--system-prompt` / `--append-system-prompt` reach the effects the
/// engine reads when it builds the prompt.
#[test]
fn system_prompt_builders_write_the_session_effects() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_system_prompt(Some("replace the prompt".into()));
    repl.with_append_system_prompt(Some("add this".into()));
    assert_eq!(
        repl.host.session.effects.override_system_prompt.as_deref(),
        Some("replace the prompt")
    );
    assert_eq!(
        repl.host.session.effects.append_system_prompt.as_deref(),
        Some("add this")
    );

    // Explicit option values can be cleared, too.
    repl.with_system_prompt(None);
    assert!(repl.host.session.effects.override_system_prompt.is_none());
}

/// The baseline team tools are replaced with ones that own a real
/// `TeamManager`, so a call gets a team id instead of "manager not
/// available in this context".
#[tokio::test]
async fn team_tools_use_the_session_manager() {
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
    let dispatcher = repl.host.agents.dispatcher.take().unwrap();
    let registry = dispatcher.registry();
    let ctx = codape_tools::ToolContext::new(
        codape_tools::ExecutionContext::Normal,
        std::path::Path::new("/tmp"),
    );

    let created = registry
        .get_tool("TeamCreate")
        .unwrap()
        .execute(
            codape_tools::ToolInput {
                call_id: "1".into(),
                name: "TeamCreate".into(),
                arguments: serde_json::json!({"name": "alpha"}),
            },
            ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(created.output, "team_0");

    let deleted = registry
        .get_tool("TeamDelete")
        .unwrap()
        .execute(
            codape_tools::ToolInput {
                call_id: "2".into(),
                name: "TeamDelete".into(),
                arguments: serde_json::json!({"team_id": "team_0"}),
            },
            ctx,
        )
        .await
        .unwrap();
    assert_eq!(deleted.output, "deleted team_0");
}

/// The MCP resource listing is wired to the session slot: with no manager
/// it reports an empty list rather than "handle not available".
#[tokio::test]
async fn mcp_resource_tools_are_wired_to_the_session_slot() {
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
    let dispatcher = repl.host.agents.dispatcher.take().unwrap();
    let ctx = codape_tools::ToolContext::new(
        codape_tools::ExecutionContext::Normal,
        std::path::Path::new("/tmp"),
    );
    let listed = dispatcher
        .registry()
        .get_tool("ListMcpResources")
        .unwrap()
        .execute(
            codape_tools::ToolInput {
                call_id: "1".into(),
                name: "ListMcpResources".into(),
                arguments: serde_json::json!({}),
            },
            ctx,
        )
        .await
        .unwrap();
    assert_eq!(listed.output, "[]");
}

#[test]
fn prompt_command_names_keep_only_identifier_characters() {
    assert_eq!(
        prompt_command_name("my server", "review/file"),
        "mcp__my_server__review_file"
    );
    assert_eq!(
        prompt_command_name("srv-1", "ask.questions"),
        "mcp__srv_1__ask_questions"
    );
    assert_eq!(sanitize_prompt_component("a-b c"), "a_b_c");
    assert_eq!(sanitize_prompt_component("keep_1"), "keep_1");
}

/// A configured MCP prefix reaches the prompt slash commands too; without
/// the default they would name a tool the registry does not have.
#[test]
fn a_custom_mcp_prefix_reaches_prompt_commands() {
    codape_mcp::proxy::set_mcp_prefix_for_test(Some("custom_"));
    assert_eq!(
        prompt_command_name("my server", "review/file"),
        "custom_my_server__review_file"
    );
    codape_mcp::proxy::set_mcp_prefix_for_test(Some(""));
    // No prefix: the raw prompt name, matching how tools are exposed.
    assert_eq!(prompt_command_name("srv", "ask"), "ask");
    codape_mcp::proxy::clear_mcp_prefix_override();
}

fn sample_prompt() -> codape_mcp::prompts::ServerPrompt {
    codape_mcp::prompts::ServerPrompt {
        server: "my server".into(),
        prompt: codape_mcp::prompts::McpPromptInfo {
            name: "review/file".into(),
            description: Some("Review a file".into()),
            arguments: vec![codape_mcp::prompts::McpPromptArgument {
                name: "path".into(),
                description: None,
                required: true,
            }],
        },
    }
}

#[test]
fn prompt_commands_are_registered_for_discovered_prompts() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    let manager = Arc::new(codape_mcp::manager::McpManager::new());
    manager.register_prompt(sample_prompt());
    repl.with_mcp_manager(manager);

    let command = repl
        .host
        .commands
        .find("mcp__my_server__review_file")
        .expect("the sanitised prompt command is registered");
    assert_eq!(command.description, "Review a file");

    // A second refresh must not register the same command twice.
    let before = repl.host.commands.len();
    repl.refresh_mcp_prompt_commands();
    assert_eq!(repl.host.commands.len(), before);
}

#[test]
fn refresh_registers_prompts_discovered_after_the_manager_was_attached() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    let manager = Arc::new(codape_mcp::manager::McpManager::new());
    repl.with_mcp_manager(Arc::clone(&manager));
    assert!(
        repl.host
            .commands
            .find("mcp__my_server__review_file")
            .is_none()
    );

    // A server that connects (or pushes prompts/list_changed) updates the
    // manager's registry; the next refresh exposes the command.
    manager.register_prompt(sample_prompt());
    repl.refresh_mcp_prompt_commands();
    assert!(
        repl.host
            .commands
            .find("mcp__my_server__review_file")
            .is_some()
    );
}

#[test]
fn prompt_result_renders_messages_for_the_transcript() {
    use codape_mcp::prompts::{McpPromptContent, McpPromptMessage, McpPromptResult};

    let result = McpPromptResult {
        description: Some("Resolved".into()),
        messages: vec![
            McpPromptMessage {
                role: "user".into(),
                content: McpPromptContent::Text {
                    text: "hello".into(),
                },
            },
            McpPromptMessage {
                role: "assistant".into(),
                content: McpPromptContent::Image {
                    data: "AAAA".into(),
                    mime_type: "image/png".into(),
                },
            },
        ],
    };
    let command = prompt_result_command(&result);
    assert!(!command.state_changed);
    assert!(
        command.output.starts_with("Resolved\n[user]\nhello"),
        "{}",
        command.output
    );
    assert!(command.output.contains("[assistant]\n[image: image/png]"));
    assert!(!command.output.contains("AAAA"));
}

// ── Mod submissions ─────────────────────────────────────────────────────

#[test]
fn mod_drain_is_a_no_op_with_an_empty_queue() {
    let mut queue = std::collections::VecDeque::new();

    assert_eq!(
        plan_mod_drain(&mut queue, 0, 0),
        Vec::<ModDrainAction>::new()
    );
}

#[test]
fn mod_drain_submits_queued_messages_in_order() {
    let mut queue = std::collections::VecDeque::from(["first".to_string(), "second".to_string()]);

    assert_eq!(
        plan_mod_drain(&mut queue, 0, 0),
        vec![
            ModDrainAction::Submit("first".to_string()),
            ModDrainAction::Submit("second".to_string()),
        ]
    );
    assert!(queue.is_empty());
}

#[test]
fn mod_drain_stops_after_three_consecutive_auto_turns() {
    let mut queue = std::collections::VecDeque::from([
        "a".to_string(),
        "b".to_string(),
        "c".to_string(),
        "d".to_string(),
    ]);

    // The first idle boundary plans three turns and keeps the fourth.
    assert_eq!(
        plan_mod_drain(&mut queue, 0, 0),
        vec![
            ModDrainAction::Submit("a".to_string()),
            ModDrainAction::Submit("b".to_string()),
            ModDrainAction::Submit("c".to_string()),
        ]
    );
    assert_eq!(queue, std::collections::VecDeque::from(["d".to_string()]));

    // Once three auto-turns have run, the guard drops the rest with one
    // system notice instead of starting a fourth.
    let actions = plan_mod_drain(&mut queue, MAX_AUTO_MOD_TURNS, MAX_AUTO_MOD_TURNS);
    assert_eq!(actions.len(), 1);
    match &actions[0] {
        ModDrainAction::Notice(text) => {
            assert!(text.contains("auto-turn limit"), "{text}");
            assert!(text.contains("1 queued mod message(s) dropped"), "{text}");
        }
        unsupported @ ModDrainAction::Submit(_) => {
            panic!("expected a notice, got {unsupported:?}");
        }
    }
    assert!(queue.is_empty(), "the dropped backlog must not replay");
}

#[test]
fn mod_drain_enforces_the_per_turn_submission_cap() {
    let mut queue: std::collections::VecDeque<String> =
        (0..10).map(|index| format!("message {index}")).collect();

    let plan = plan_mod_drain(&mut queue, 0, MAX_MOD_PROMPTS_PER_TURN - 1);
    assert_eq!(
        plan,
        vec![ModDrainAction::Submit("message 0".to_string())],
        "only the remaining slot is used"
    );
    assert_eq!(queue.len(), 9);

    let actions = plan_mod_drain(&mut queue, 1, MAX_MOD_PROMPTS_PER_TURN);
    assert_eq!(actions.len(), 1);
    match &actions[0] {
        ModDrainAction::Notice(text) => {
            assert!(text.contains("submission limit"), "{text}");
        }
        ModDrainAction::Submit(text) => panic!("expected a notice, got {text:?}"),
    }
    assert!(queue.is_empty());
}

#[test]
fn headless_drain_uses_the_same_auto_turn_cap() {
    // Headless and interactive share `plan_mod_drain`; a ten-message queue
    // still yields at most three turns before the guard stops it.
    let mut queue: std::collections::VecDeque<String> =
        (0..10).map(|index| format!("message {index}")).collect();

    let plan = plan_mod_drain(&mut queue, 0, 0);

    assert_eq!(plan.len(), MAX_AUTO_MOD_TURNS);
    assert!(
        plan.iter()
            .all(|action| matches!(action, ModDrainAction::Submit(_)))
    );
    assert_eq!(queue.len(), 7, "the rest waits for a later idle boundary");
}

// ── Gap 9: Ctrl+R, `!` shell mode, `@` mentions ──────────────────────────

fn press(code: KeyCode) -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

#[allow(unused_imports)]
use crossterm::event::{KeyCode, KeyModifiers};

/// Driving `handle_key_event` needs a dispatcher, which only
/// `with_engine` builds; the double never answers a turn here.
fn repl_with_keys(cwd: &std::path::Path) -> ReplLoop {
    let api = ReadThenAnswerApi {
        call: Arc::new(std::sync::Mutex::new(0)),
        expected_contents: "unused",
    };
    let mut repl = ReplLoop::with_engine(
        Box::new(api),
        cwd.to_string_lossy().into_owned(),
        ModelId::sonnet(),
    );
    repl.with_no_persistence(true);
    repl
}

// ── The slash-command half of `process_tui_input` ────────────────────────
//
// Routing a typed line to the right handler is the part of the TUI the
// `codape-commands` tests cannot reach: they call the registry directly,
// so the argument split, the built-in arms, the pipe, the destructive
// confirmation and the prompt-command hand-off are all exercised only
// here.

/// A loop whose command history and macros live in their own directory.
///
/// `init_command_persistence` already keeps a test build off the real
/// config home, so this is what makes the two files observable: the test
/// can then assert that a command really was recorded, and that macros
/// really are per-session, without either assertion depending on files
/// the developer happens to have.
fn repl_with_isolated_state(cwd: &std::path::Path, state: &std::path::Path) -> ReplLoop {
    let mut repl = repl_with_keys(cwd);
    // The constructor already read the real files in; a fresh pair is what
    // makes this session's history and macros the ones the test defines.
    repl.command_history = CommandHistory::new(1000);
    repl.command_history
        .set_file_path(state.join("command_history.jsonl"));
    repl.host.macro_registry = MacroRegistry::new();
    repl.host
        .macro_registry
        .set_file_path(state.join("macros.json"));
    repl
}

/// The state `process_tui_input` takes, so a test can call it by name.
struct TuiHarness {
    repl: ReplLoop,
    ui: codape_ui::state::UiState,
    thinking: bool,
    phase: InteractivePhase,
    query_done_rx:
        Option<tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>>,
    elicit_rx: Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
    tui_elicit_rx: Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
    queued: std::collections::VecDeque<String>,
}

impl TuiHarness {
    fn new(cwd: &std::path::Path, state: &std::path::Path) -> Self {
        Self {
            repl: repl_with_isolated_state(cwd, state),
            ui: codape_ui::state::UiState::new(),
            thinking: false,
            phase: InteractivePhase::Idle,
            query_done_rx: None,
            elicit_rx: None,
            tui_elicit_rx: None,
            queued: std::collections::VecDeque::new(),
        }
    }

    fn submit(&mut self, text: &str) {
        self.repl.process_tui_input(
            text,
            &mut self.ui,
            &mut self.thinking,
            &mut self.phase,
            &mut self.query_done_rx,
            &mut self.elicit_rx,
            &mut self.tui_elicit_rx,
            &mut self.queued,
        );
    }

    /// Every transcript row, so an assertion can say what was on screen
    /// when it failed.
    fn screen(&self) -> String {
        self.ui
            .messages
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Answer the top dialog with one key, the way the event loop does.
    async fn press(&mut self, key: crossterm::event::KeyEvent) {
        let mut live = InteractiveLive::new();
        self.press_with(&mut live, key).await;
    }

    /// Press a key with the caller's `live`, so a sequence of presses can
    /// share the chord tracker the way the event loop does.
    async fn press_with(
        &mut self,
        live: &mut InteractiveLive,
        key: crossterm::event::KeyEvent,
    ) -> TuiKeyFlow {
        let mut vim = codape_ui::vim::VimState::new_insert();
        self.repl
            .handle_key_event(
                key,
                &mut self.ui,
                live,
                &mut vim,
                &mut self.thinking,
                &mut self.query_done_rx,
                &mut self.elicit_rx,
                &mut self.tui_elicit_rx,
                &mut self.queued,
            )
            .await
    }
}

#[tokio::test]
async fn a_slash_command_reaches_the_registry_and_is_recorded_in_history() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    harness.submit("/version");

    let screen = harness.screen();
    assert!(
        screen.contains("Codape"),
        "the registry did not answer: {screen}"
    );
    assert!(
        !screen.contains("Unknown command"),
        "a registered command was not found: {screen}"
    );
    // The history line is what the composer's up-arrow and the `/` palette
    // replay, so a command that ran without being recorded is a command
    // the person cannot repeat.
    let recorded: Vec<&str> = harness
        .repl
        .command_history
        .list(10)
        .iter()
        .map(|entry| entry.cmd.as_str())
        .collect();
    assert_eq!(recorded, vec!["version"], "history: {recorded:?}");
    // A slash command is not a turn.
    assert!(!harness.thinking, "a slash command started a query");
    assert!(harness.queued.is_empty(), "a slash command queued a turn");
}

#[tokio::test]
async fn an_unknown_slash_command_says_so_instead_of_becoming_a_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    harness.submit("/nosuchthing now");

    let screen = harness.screen();
    assert!(
        screen.contains("Unknown command: /nosuchthing"),
        "the miss was not reported: {screen}"
    );
    // Falling through to the turn path would send "/nosuchthing now" to the
    // model, which is how a typo turns into a billed request.
    assert!(!harness.thinking, "an unknown command started a turn");
    assert!(
        harness.queued.is_empty(),
        "an unknown command queued a turn"
    );
}

#[tokio::test]
async fn a_pipe_runs_every_segment_and_joins_the_output() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    harness.submit("/version | /usage");

    let screen = harness.screen();
    assert!(
        screen.contains("Codape"),
        "the first segment did not run: {screen}"
    );
    assert!(
        screen.contains("Token Usage"),
        "the second segment did not run: {screen}"
    );
    // The separator is how a reader tells where one segment's output ends.
    assert!(
        screen.contains("\n---\n"),
        "segments were not separated: {screen}"
    );
    // The joined block is one assistant row, not two system rows: it is a
    // result the model could equally have produced.
    let roles: Vec<_> = harness
        .ui
        .messages
        .messages
        .iter()
        .filter(|message| message.content.contains("---"))
        .map(|message| message.role)
        .collect();
    assert_eq!(
        roles,
        vec![codape_ui::message_list::MessageRole::Assistant],
        "a pipe did not produce one assistant row"
    );
}

#[tokio::test]
async fn a_destructive_command_asks_before_it_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    harness.submit("/clear");

    assert!(
        matches!(
            harness.ui.overlays.top(),
            Some(codape_ui::overlay::Overlay::Confirm { .. })
        ),
        "no confirmation for a destructive command: {:?}",
        harness.ui.overlays.top()
    );
    assert_eq!(
        harness
            .repl
            .host
            .permissions
            .pending_destructive_cmd
            .as_ref()
            .map(|(cmd, args)| (cmd.as_str(), args.len())),
        Some(("clear", 0))
    );

    // Answering no drops the work instead of running it later.
    harness.press(press(KeyCode::Char('n'))).await;
    assert!(
        harness
            .repl
            .host
            .permissions
            .pending_destructive_cmd
            .is_none(),
        "a refused command stayed queued"
    );
    assert!(
        harness.screen().contains("Command cancelled."),
        "the refusal was not said: {}",
        harness.screen()
    );

    // Answering yes runs exactly the command that was held, arguments and
    // all, through the same path the unconfirmed command would have taken.
    harness.submit("/clear");
    harness.press(press(KeyCode::Char('y'))).await;
    assert!(
        harness.screen().contains("Session cleared"),
        "the confirmed command did not run: {}",
        harness.screen()
    );
}

#[tokio::test]
async fn a_prompt_command_expands_into_a_turn_rather_than_printing_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let commands = tempfile::tempdir().unwrap();
    std::fs::write(
        commands.path().join("note-this.md"),
        "---\ndescription: Review a file\n---\nReview $1 carefully.\n",
    )
    .unwrap();

    let mut harness = TuiHarness::new(tmp.path(), state.path());
    harness
        .repl
        .with_custom_command_dirs(&[commands.path().to_path_buf()]);
    // A turn is already running, so the expansion has to wait for it. This
    // is the branch that keeps a prompt command from starting a second
    // turn on top of the first.
    harness.thinking = true;

    harness.submit("/note-this src/lib.rs");

    let screen = harness.screen();
    assert!(
        screen.contains("→ /note-this"),
        "the run was not named: {screen}"
    );
    assert!(
        screen.contains("Review src/lib.rs carefully."),
        "the arguments were not substituted: {screen}"
    );
    assert_eq!(
        harness.queued.len(),
        1,
        "the expansion was not queued: {:?}",
        harness.queued
    );
    assert!(
        harness.queued[0].contains("Review src/lib.rs carefully."),
        "the queued text is not the expanded prompt: {:?}",
        harness.queued
    );
    // The queued prompt is on screen as the user's own message, because a
    // turn nobody can see waiting is a turn people submit twice.
    assert!(
        harness
            .ui
            .messages
            .messages
            .iter()
            .any(
                |message| message.role == codape_ui::message_list::MessageRole::User
                    && message.content.contains("Review src/lib.rs")
            ),
        "the expansion has no user row: {screen}"
    );
}

#[tokio::test]
async fn the_mcp_builtin_answers_from_the_command_context() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    harness.submit("/mcp list");

    let screen = harness.screen();
    assert!(
        screen.contains("MCP"),
        "`/mcp list` did not answer: {screen}"
    );
    // No manager is attached to a bare loop, so the honest answer is that
    // nothing is connected — not an empty listing that reads as "connected
    // to nothing".
    assert!(
        screen.contains("Not connected"),
        "the unconnected state was not stated: {screen}"
    );
    assert!(!harness.thinking, "`/mcp` started a turn");
}

#[tokio::test]
async fn disabling_slash_commands_also_disables_the_builtin_exit() {
    // `--disable-slash-commands` used to leave the built-ins running, so
    // `/exit` still ended the session and the flag only hid commands from
    // `/help`.
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());
    harness.repl.with_no_slash_commands(true);

    harness.submit("/exit");

    assert!(
        harness.repl.host.running,
        "the built-in exit ran despite the flag: {}",
        harness.screen()
    );
}

#[tokio::test]
async fn a_bare_model_opens_the_picker_and_effort_reads_back_what_was_set() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    // A bare `/model` is a request to choose, not to be told the current
    // name: the picker is the only place the effort level is visible too.
    harness.submit("/model");
    assert!(
        matches!(
            harness.ui.overlays.top(),
            Some(codape_ui::overlay::Overlay::ModelPicker(_))
        ),
        "`/model` did not open the chooser: {:?}",
        harness.ui.overlays.top()
    );

    // `/effort` with no argument reports, and with one it sets — through
    // the same call the picker makes, so the two cannot disagree.
    harness.ui.overlays.clear();
    harness.submit("/effort");
    assert!(
        harness
            .ui
            .notifications
            .latest()
            .is_some_and(|note| note.message.contains("Reasoning effort: off")),
        "`/effort` did not report the current level"
    );

    harness.submit("/effort high");
    assert_eq!(
        harness
            .repl
            .host
            .model
            .reasoning_effort
            .map(codape_core::api_client::ReasoningEffort::as_str),
        Some("high"),
        "`/effort high` did not set the level"
    );
}

#[tokio::test]
async fn a_typed_prompt_during_a_turn_is_queued_and_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());
    // The engine was moved into the running turn, so this is exactly the
    // shape the loop is in mid-answer.
    harness.repl.host.session.engine = None;
    harness.thinking = true;

    harness.submit("and also check the tests");

    assert_eq!(
        harness.queued.len(),
        1,
        "the prompt was not queued: {:?}",
        harness.queued
    );
    assert_eq!(harness.queued[0], "and also check the tests");
    // Without a visible marker the line looks lost, and the person types
    // it again — which then runs it twice.
    assert!(
        harness
            .screen()
            .contains("[Queued until current turn finishes]"),
        "the queue was not shown: {}",
        harness.screen()
    );
}

#[tokio::test]
async fn a_loop_with_no_engine_says_so_rather_than_swallowing_the_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = ReplLoop::new(tmp.path().to_string_lossy().into_owned(), ModelId::sonnet());
    repl.with_no_persistence(true);
    let mut harness = TuiHarness {
        repl,
        ui: codape_ui::state::UiState::new(),
        thinking: false,
        phase: InteractivePhase::Idle,
        query_done_rx: None,
        elicit_rx: None,
        tui_elicit_rx: None,
        queued: std::collections::VecDeque::new(),
    };

    harness.submit("hello");

    assert!(
        harness.screen().contains("[No engine configured]"),
        "the missing engine was not reported: {}",
        harness.screen()
    );
    assert!(!harness.thinking);
    assert!(harness.queued.is_empty());
}

#[tokio::test]
async fn resume_refuses_while_a_turn_is_running() {
    // Resuming swaps the session out from under the turn that is writing
    // it. The guard is the only thing standing between the two.
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());
    harness.thinking = true;

    harness.submit("/resume some-session-id");

    assert!(
        harness
            .screen()
            .contains("Finish or cancel the active turn before resuming"),
        "the guard was not reported: {}",
        harness.screen()
    );
}

#[tokio::test]
async fn open_puts_the_file_in_the_pane_and_reports_a_missing_one() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("notes.txt"), "the file body\n").unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    harness.submit("/open notes.txt");

    assert_eq!(harness.ui.left_pane_content, "the file body\n");
    assert!(
        matches!(
            harness.ui.layout_mode,
            codape_ui::state::LayoutMode::HorizontalSplit { .. }
        ),
        "the pane was filled but not shown: {:?}",
        harness.ui.layout_mode
    );
    assert!(harness.screen().contains("Opened notes.txt"));

    // A path that cannot be read is reported in the transcript, not left
    // as a silent no-op that looks like the key did not work.
    harness.submit("/open missing.txt");
    assert!(
        harness.screen().contains("Failed to open missing.txt"),
        "a failed open was silent: {}",
        harness.screen()
    );

    // `/open` with no argument is a usage error rather than a blank pane.
    harness.submit("/open");
    assert!(harness.screen().contains("Usage: /open <path>"));
}

#[tokio::test]
async fn a_defined_macro_runs_its_commands_through_the_full_path() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    harness.submit("/macro define greet /version");
    assert!(
        harness.screen().contains("Defined macro 'greet'"),
        "the macro was not defined: {}",
        harness.screen()
    );
    assert!(harness.repl.host.macro_registry.has("greet"));

    // Invoking the macro name goes through `execute_single_command`, so a
    // segment is allowed to be a built-in or a registry command and the
    // macro is not a second, weaker dispatcher.
    harness.submit("/greet");
    assert!(
        harness.screen().contains("Codape"),
        "the macro's command did not run: {}",
        harness.screen()
    );
    assert!(!harness.thinking, "a macro started a turn");
}

#[tokio::test]
async fn compact_and_plan_answer_from_the_session_they_are_attached_to() {
    use codape_core::types::{Message, MessageContent};

    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    // A session with nothing in it is a real answer, not an error: the
    // command reports that there is nothing to compact rather than
    // claiming it compacted zero messages.
    harness.submit("/compact");
    assert!(
        harness.screen().contains("already compact"),
        "/compact on an empty session: {}",
        harness.screen()
    );

    // Give the session enough messages that compaction has something to
    // do, then compact. The engine owns the messages; `/compact` has to
    // reach through to it rather than truncating the view.
    {
        let engine = harness.repl.host.session.engine.as_mut().expect("engine");
        let mut session = engine.session().clone();
        for index in 0..12 {
            session.messages.push(Message {
                role: if index % 2 == 0 {
                    codape_core::types::Role::User
                } else {
                    codape_core::types::Role::Assistant
                },
                content: MessageContent::Text(format!("message {index}")),
            });
        }
        engine.set_session(session);
    }
    harness.submit("/compact");
    assert!(
        harness.screen().contains("Context compacted")
            || harness.screen().contains("already compact"),
        "/compact did not answer: {}",
        harness.screen()
    );

    // `/plan` puts the current plan in an overlay rather than appending a
    // paragraph, and an empty plan is stated as such.
    harness.ui.overlays.clear();
    harness.submit("/plan");
    let Some(codape_ui::overlay::Overlay::Detail { title, body, .. }) = harness.ui.overlays.top()
    else {
        panic!(
            "`/plan` did not open a detail overlay: {:?}",
            harness.ui.overlays.top()
        );
    };
    assert_eq!(title, "Current Plan");
    assert!(body.contains("No active plan"), "{body}");
}

/// `/copy` used to write the literal string `(last message content)` and
/// report success: the dispatcher gave it a message *count*, and a count
/// cannot be copied. This drives the real TUI path so the assertion is
/// about what reaches the clipboard, not about what a handler returned.
///
/// Run in the `ENV_LOCK` and with `pbcopy` replaced on `PATH`, because a
/// test that copied to the developer's real clipboard would be another way
/// of writing to something that is not the test's.
///
/// Unix only, and not because the command is Unix only. A PATH shim cannot
/// stand in for the helper on Windows: `CreateProcessW` resolves
/// `clip` to `%SystemRoot%\System32\clip.exe` before it ever consults
/// `PATH`, so a `clip` script on the front of `PATH` is not what runs. This
/// test did run there, reached the real `clip.exe`, and wrote the session
/// to the runner's clipboard before failing on the missing capture file —
/// the exact thing the paragraph above promises it will not do. There is no
/// seam to intercept, so the honest fix is to state the platform the
/// interception works on rather than leave a test that lies about it. The
/// Windows helper is covered by `codape_core::clipboard`'s platform test,
/// which reads the table `clip` comes from instead of running it.
#[cfg(unix)]
#[tokio::test]
#[allow(unsafe_code)] // PATH mutation is unsafe in edition 2024; ENV_LOCK guards it.
#[allow(clippy::await_holding_lock)] // ENV_LOCK keeps the fake `pbcopy` on PATH across the await, on purpose.
async fn copy_puts_the_session_text_on_the_clipboard() {
    use codape_core::types::{Message, MessageContent};

    let _guard = crate::ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let copied = tmp.path().join("clipboard.txt");
    // A stand-in `pbcopy` (and `xclip`) that records its stdin instead of
    // touching the system clipboard. Written as a shell script so the test
    // does not need a second binary to exist, and named after all three
    // clipboard tools so it works on whichever platform runs it.
    let script = format!("#!/bin/sh\ncat > '{}'\n", copied.display());
    for name in ["pbcopy", "xclip", "clip"] {
        let path = bin.join(name);
        std::fs::write(&path, &script).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            perms.set_mode(0o755);
        }
        std::fs::set_permissions(&path, perms).unwrap();
    }

    // In front of PATH, never in place of it: `ENV_LOCK` is cooperative
    // and concurrent tests still need the real directories for `sh` and
    // friends. See `tmux.rs` for the interference this cost once.
    let previous = std::env::var_os("PATH");
    // `bin` is moved into the iterator: nothing below needs it again.
    let mock_first = std::env::join_paths(
        std::iter::once(bin).chain(
            previous
                .as_deref()
                .map(std::env::split_paths)
                .into_iter()
                .flatten(),
        ),
    )
    .unwrap();
    // SAFETY: `ENV_LOCK` is held for this test.
    unsafe { std::env::set_var("PATH", &mock_first) };

    let mut harness = TuiHarness::new(tmp.path(), tmp.path());
    {
        let engine = harness.repl.host.session.engine.as_mut().expect("engine");
        let mut session = engine.session().clone();
        session
            .messages
            .push(Message::user("what does this test prove"));
        session.messages.push(Message {
            role: codape_core::types::Role::Assistant,
            content: MessageContent::Text("that /copy copies real text".into()),
        });
        engine.set_session(session);
    }

    harness.submit("/copy");

    // SAFETY: as above.
    unsafe {
        match previous {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }

    let screen = harness.screen();
    assert!(
        screen.contains("Copied the transcript"),
        "/copy did not report copying the transcript: {screen}"
    );
    let written = std::fs::read_to_string(&copied).expect("`/copy` wrote nothing to the clipboard");
    assert!(
        written.contains("what does this test prove"),
        "the clipboard does not contain the session's text: {written:?}"
    );
    assert!(
        written.contains("that /copy copies real text"),
        "the clipboard is missing the assistant turn: {written:?}"
    );
    assert!(
        !written.contains("(last message content)"),
        "/copy still writes its old placeholder: {written:?}"
    );
}

/// A chord typed through the key handler runs the action bound to it.
///
/// The unit tests in `codape_ui::keybindings` pin the parser and the
/// tracker; this pins that the REPL actually consults the tracker before
/// its own table, so a chord in a file is not merely parsed and then
/// ignored.
#[tokio::test]
async fn a_chord_from_the_keymap_runs_its_action() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    // Help is a Dialog and closes on the next key, which makes "did it
    // open" observable without starting a turn.
    let mut bindings = harness.repl.ui.keybindings.clone();
    bindings.assign(
        codape_ui::keybindings::Action::Help,
        codape_ui::keybindings::Chord::parse("ctrl+x ctrl+e").unwrap(),
    );
    harness.repl.ui.keybindings = bindings;

    let mut live = InteractiveLive::new();
    let chat = crossterm::event::KeyModifiers::CONTROL;
    let flow = harness
        .press_with(
            &mut live,
            crossterm::event::KeyEvent::new(KeyCode::Char('x'), chat),
        )
        .await;
    assert_eq!(
        flow,
        TuiKeyFlow::Handled,
        "the first half of the chord was not held"
    );
    assert!(
        harness.ui.overlays.top().is_none(),
        "the first half opened something instead of waiting: {:?}",
        harness.ui.overlays.top()
    );
    assert!(
        live.chord.is_pending(),
        "the first half was not recorded as a held sequence"
    );

    harness
        .press_with(
            &mut live,
            crossterm::event::KeyEvent::new(KeyCode::Char('e'), chat),
        )
        .await;
    assert!(
        matches!(
            harness.ui.overlays.top(),
            Some(codape_ui::overlay::Overlay::Detail { title, .. }) if title == "Help"
        ),
        "the completed chord did not run the help action: {:?}",
        harness.ui.overlays.top()
    );
}

/// A prefix with no second half falls back to what the key means alone.
///
/// The event loop owns the timer, so this test plays its part: it holds
/// the prefix, expires it the way the loop does, and presses the replayed
/// key. If the tracker dropped the prefix instead, `ctrl+x` would stop
/// opening the editor the moment anything was bound to `ctrl+x …`.
#[tokio::test]
async fn an_expired_prefix_still_opens_the_external_editor() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    let mut bindings = harness.repl.ui.keybindings.clone();
    bindings.assign(
        codape_ui::keybindings::Action::Help,
        codape_ui::keybindings::Chord::parse("ctrl+x ctrl+e").unwrap(),
    );
    harness.repl.ui.keybindings = bindings;

    let mut live = InteractiveLive::new();
    let ctrl = crossterm::event::KeyModifiers::CONTROL;
    let x = crossterm::event::KeyEvent::new(KeyCode::Char('x'), ctrl);
    harness.press_with(&mut live, x).await;
    assert!(live.chord.is_pending());

    let replay = live.chord.expire().expect("the prefix was not replayed");
    let flow = harness.press_with(&mut live, replay).await;
    assert_eq!(
        flow,
        TuiKeyFlow::ExternalEditor,
        "the replayed ctrl+x did not reach the editor binding"
    );
}

/// `shift+up` walks a line at a time up the transcript, and `esc` drops
/// what was selected.
///
/// The unit tests in `codape_ui::state` pin the arithmetic; this pins that
/// the keys are bound to it, reach it through the same table the rest of
/// the shortcuts use, and leave the transcript's own keys (the plain
/// arrows) alone.
#[tokio::test]
async fn shift_arrows_select_the_transcript_from_the_newest_line() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());
    // The renderer records this in a real frame; a harness has no frame.
    harness.ui.messages.area = ratatui::layout::Rect {
        x: 0,
        y: 2,
        width: 40,
        height: 10,
    };

    let shift = KeyModifiers::SHIFT;
    let mut live = InteractiveLive::new();
    harness
        .press_with(
            &mut live,
            crossterm::event::KeyEvent::new(KeyCode::Up, shift),
        )
        .await;
    let selection = harness
        .ui
        .selection
        .expect("shift+up did not start a selection");
    assert_eq!(
        selection.normalized(),
        ((0, 10), (39, 11)),
        "the first press selects the newest line upward one row"
    );

    harness
        .press_with(
            &mut live,
            crossterm::event::KeyEvent::new(KeyCode::Up, shift),
        )
        .await;
    assert_eq!(
        harness
            .ui
            .selection
            .expect("the selection was dropped")
            .normalized(),
        ((0, 9), (39, 11))
    );
    assert!(
        harness.ui.input.text.is_empty(),
        "the selection keys typed into the prompt: {:?}",
        harness.ui.input.text
    );

    // The plain arrow keeps its own meaning: it scrolls, and it does not
    // move the selection.
    harness
        .press_with(
            &mut live,
            crossterm::event::KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        )
        .await;
    assert_eq!(
        harness
            .ui
            .selection
            .expect("the selection was dropped")
            .normalized(),
        ((0, 9), (39, 11)),
        "the scroll key moved the selection"
    );

    // Esc ends it, which is what Esc means everywhere else.
    harness
        .press_with(
            &mut live,
            crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )
        .await;
    assert!(
        harness.ui.selection.is_none(),
        "esc left the selection up: {:?}",
        harness.ui.selection
    );
}

/// A selection follows the transcript's rectangle, not the screen's.
///
/// The keys remember rows, and a row only means the newest line while the
/// transcript still reaches it. A wrapped prompt gives rows back to the
/// chrome below, and an extension pressed after that has to walk up from
/// where the transcript now ends — otherwise one press takes a row above
/// the newest line, and a copy takes the input rule with it.
#[tokio::test]
async fn an_extension_walks_from_where_the_transcript_now_ends() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());
    harness.ui.messages.area = ratatui::layout::Rect {
        x: 0,
        y: 2,
        width: 40,
        height: 10,
    };

    let shift = KeyModifiers::SHIFT;
    let mut live = InteractiveLive::new();
    harness
        .press_with(
            &mut live,
            crossterm::event::KeyEvent::new(KeyCode::Up, shift),
        )
        .await;
    assert_eq!(
        harness.ui.selection.expect("no selection").normalized(),
        ((0, 10), (39, 11))
    );

    // The input grows by three rows, so the transcript ends at row 8.
    harness.ui.messages.area = ratatui::layout::Rect {
        height: 7,
        ..harness.ui.messages.area
    };
    harness
        .press_with(
            &mut live,
            crossterm::event::KeyEvent::new(KeyCode::Up, shift),
        )
        .await;

    assert_eq!(
        harness
            .ui
            .selection
            .expect("the selection was dropped")
            .normalized(),
        ((0, 7), (39, 8)),
        "the extension walked from the row the transcript no longer has"
    );
    assert_eq!(
        harness
            .ui
            .selection
            .expect("the selection was dropped")
            .transcript(),
        Some(harness.ui.messages.area),
        "the selection did not adopt the transcript it was extended in"
    );
}

#[tokio::test]
async fn ctrl_shift_c_reports_the_copy_instead_of_doing_it_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    // The handler cannot reach the frame snapshot or the clipboard, so it
    // reports the intent and the event loop performs it. This pins that
    // contract: the key resolves, and it does not fall through to the
    // prompt as a literal character.
    let flow = {
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();
        harness
            .repl
            .handle_key_event(
                crossterm::event::KeyEvent::new(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                ),
                &mut harness.ui,
                &mut live,
                &mut vim,
                &mut harness.thinking,
                &mut harness.query_done_rx,
                &mut harness.elicit_rx,
                &mut harness.tui_elicit_rx,
                &mut harness.queued,
            )
            .await
    };

    assert_eq!(
        flow,
        TuiKeyFlow::CopyTranscript,
        "ctrl+shift+c did not ask the loop to copy the transcript"
    );
    assert!(
        harness.ui.input.text.is_empty(),
        "the copy key typed into the prompt: {:?}",
        harness.ui.input.text
    );
}

#[tokio::test]
async fn ctrl_shift_c_is_still_the_way_out_of_a_dialog() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    // With something modal up, the copy action declines (the key table is
    // not what has the keyboard), and the interrupt has to catch the key
    // instead of letting it type a `c` behind the dialog or do nothing.
    harness
        .ui
        .overlays
        .push(codape_ui::overlay::Overlay::Detail {
            title: "Help".to_string(),
            body: "keys".to_string(),
            scroll: 0,
        });

    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();
    let flow = harness
        .repl
        .handle_key_event(
            crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            &mut harness.ui,
            &mut live,
            &mut vim,
            &mut harness.thinking,
            &mut harness.query_done_rx,
            &mut harness.elicit_rx,
            &mut harness.tui_elicit_rx,
            &mut harness.queued,
        )
        .await;

    assert_eq!(flow, TuiKeyFlow::Handled, "the dialog was left open");
    assert!(
        !harness.ui.overlays.is_active(),
        "ctrl+shift+c did not close the dialog, and did not copy either"
    );
}

#[tokio::test]
async fn plain_ctrl_c_still_interrupts_rather_than_copying() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    // The two meanings share a letter. This pins which one wins without
    // shift: with a line typed, ctrl+c clears it, exactly as before the
    // copy key existed.
    harness.ui.input.text = "half a prompt".to_string();
    harness.ui.input.cursor = harness.ui.input.text.len();

    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();
    let flow = harness
        .repl
        .handle_key_event(
            crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut harness.ui,
            &mut live,
            &mut vim,
            &mut harness.thinking,
            &mut harness.query_done_rx,
            &mut harness.elicit_rx,
            &mut harness.tui_elicit_rx,
            &mut harness.queued,
        )
        .await;

    assert_eq!(
        flow,
        TuiKeyFlow::Handled,
        "plain ctrl+c asked for a copy instead of interrupting"
    );
    assert!(
        harness.ui.input.text.is_empty(),
        "plain ctrl+c left the cleared line behind: {:?}",
        harness.ui.input.text
    );
}

#[tokio::test]
async fn keybindings_answers_through_the_transcript() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    // `/keybindings` re-reads the files, which is what makes it useful
    // after an edit, and prints where the bindings came from. `/vim` is
    // deliberately not driven here: it writes `settings.json` in the real
    // config home, and a test has no business editing that. The write path
    // has its own test in `codape-commands`, where the directory is a
    // parameter.
    harness.submit("/keybindings");

    let screen = harness.screen();
    assert!(
        screen.contains("Keybindings"),
        "`/keybindings` printed nothing: {screen}"
    );
    assert!(
        screen.contains("Sources"),
        "`/keybindings` did not say where the bindings came from: {screen}"
    );
}

#[tokio::test]
async fn a_bare_resume_offers_the_sessions_instead_of_picking_one() {
    let tmp = tempfile::tempdir().unwrap();
    let mut harness = TuiHarness::new(tmp.path(), tmp.path());

    harness.submit("/resume");

    // "resume" with nothing after it is a request to choose. Taking the
    // newest on the person's behalf made the one case they could not see
    // the one that decided for them.
    assert!(
        matches!(
            harness.ui.overlays.top(),
            Some(codape_ui::overlay::Overlay::List(_))
        ),
        "`/resume` with no argument did not offer a list: {:?}",
        harness.ui.overlays.top()
    );
    assert!(
        !harness.screen().contains("Error"),
        "listing the sessions errored: {}",
        harness.screen()
    );
}

#[tokio::test]
async fn ctrl_r_opens_the_history_search_and_enter_puts_it_on_the_line() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    let mut ui_state = codape_ui::state::UiState::new();
    ui_state.input.history = vec!["cargo test".into(), "git status".into()];
    ui_state.input.text = "draft".into();
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();
    let mut thinking = false;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    let flow = repl
        .handle_key_event(
            ctrl('r'),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
    assert_eq!(flow, TuiKeyFlow::Handled);
    assert!(ui_state.history_search.is_some(), "Ctrl+R did not open");
    assert_eq!(
        ui_state.history_search.as_ref().unwrap().original(),
        "draft"
    );

    // Typing narrows, and the query must not land on the input line.
    for c in "git".chars() {
        repl.handle_key_event(
            press(KeyCode::Char(c)),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
    }
    assert_eq!(ui_state.input.text, "draft", "the query edited the line");
    assert_eq!(ui_state.history_search.as_ref().unwrap().query(), "git");

    // Enter accepts rather than submitting: no turn starts.
    repl.handle_key_event(
        press(KeyCode::Enter),
        &mut ui_state,
        &mut live,
        &mut vim,
        &mut thinking,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    )
    .await;
    assert!(ui_state.history_search.is_none(), "the search stayed open");
    assert_eq!(ui_state.input.text, "git status");
    assert!(!thinking, "Enter started a turn instead of accepting");
    assert!(query_done_rx.is_none());
}

#[tokio::test]
async fn the_settings_menu_opens_filters_and_closes() {
    // Opening and filtering only read the settings file; the write is
    // exercised end to end by the PTY test, which can give the child a
    // config home of its own. Driving that here would mean mutating the
    // process environment, which this crate forbids `unsafe` for.
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    let mut ui_state = codape_ui::state::UiState::new();
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();
    let mut thinking = false;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    repl.handle_key_event(
        crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT),
        &mut ui_state,
        &mut live,
        &mut vim,
        &mut thinking,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    )
    .await;
    let Some(codape_ui::overlay::Overlay::Settings(picker)) = ui_state.overlays.top() else {
        panic!("Alt+C did not open the menu: {:?}", ui_state.overlays.top());
    };
    assert_eq!(picker.title, "Settings");
    assert_eq!(
        picker.items.len(),
        crate::settings_menu::ROWS.len(),
        "the menu does not offer every row"
    );

    // Typing filters the menu rather than reaching the prompt.
    for c in "Vim".chars() {
        repl.handle_key_event(
            press(KeyCode::Char(c)),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
    }
    let Some(codape_ui::overlay::Overlay::Settings(picker)) = ui_state.overlays.top() else {
        panic!("the menu closed while filtering");
    };
    assert_eq!(picker.query, "Vim");
    assert_eq!(picker.visible().len(), 1, "the filter did not narrow");
    assert!(
        ui_state.input.text.is_empty(),
        "the filter reached the line"
    );

    // Esc closes it and leaves nothing behind.
    repl.handle_key_event(
        press(KeyCode::Esc),
        &mut ui_state,
        &mut live,
        &mut vim,
        &mut thinking,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    )
    .await;
    assert!(ui_state.overlays.top().is_none(), "the menu stayed open");
}

#[tokio::test]
async fn escaping_the_history_search_restores_the_draft() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    let mut ui_state = codape_ui::state::UiState::new();
    ui_state.input.history = vec!["cargo test".into()];
    ui_state.input.text = "kept".into();
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();
    let mut thinking = false;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    for key in [ctrl('r'), press(KeyCode::Char('x')), press(KeyCode::Esc)] {
        repl.handle_key_event(
            key,
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
    }
    assert!(ui_state.history_search.is_none());
    assert_eq!(ui_state.input.text, "kept", "Esc lost the draft");
}

/// A key from `keybindings.json` reaches the branch it names.
///
/// The point of the table is that the handler consults it rather than a
/// second copy of the defaults: a key that resolves to an action but never
/// reaches the code that performs it would make the file decorative.
#[tokio::test]
async fn a_remapped_key_reaches_its_action() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("keybindings.json");
    std::fs::write(
        &file,
        r#"{"bindings":[{"context":"Global","bindings":{"ctrl+j":"app:toggleToolOutput"}},
                        {"context":"Chat","bindings":{"esc":null}}]}"#,
    )
    .unwrap();
    let loaded = codape_ui::keybindings::KeyBindings::load(&[&file]);
    assert!(loaded.notes.is_empty(), "{:?}", loaded.notes);

    let mut repl = repl_with_keys(tmp.path());
    repl.ui.keybindings = loaded.bindings;
    let mut ui_state = codape_ui::state::UiState::new();
    ui_state.messages.push(codape_ui::message_list::Message {
        role: codape_ui::message_list::MessageRole::ToolCall,
        content: "Read(src/lib.rs)".into(),
        tool_name: Some("Read".into()),
        streaming: false,
        folded: false,
        image: None,
    });
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();
    let mut thinking = false;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    repl.handle_key_event(
        ctrl('j'),
        &mut ui_state,
        &mut live,
        &mut vim,
        &mut thinking,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    )
    .await;
    assert!(
        ui_state.messages.messages[0].folded,
        "the rebound key did not fold the tool output"
    );

    // Esc still stops a run: the default survived the file, which only
    // added a key. This is the branch the table was just moved onto, so
    // the test would catch it going back to a literal that no longer
    // matches what the session resolves.
    thinking = true;
    repl.handle_key_event(
        press(KeyCode::Esc),
        &mut ui_state,
        &mut live,
        &mut vim,
        &mut thinking,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    )
    .await;
    assert!(!thinking, "Esc no longer cancels the running turn");
}

fn alt(c: char) -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
}

/// Press `key` against a fresh UI state, for a test that only cares what
/// the key did to the overlay stack.
macro_rules! press_key {
    ($repl:expr, $ui_state:expr, $live:expr, $vim:expr, $key:expr) => {{
        let mut thinking = false;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();
        $repl
            .handle_key_event(
                $key,
                $ui_state,
                $live,
                $vim,
                &mut thinking,
                &mut query_done_rx,
                &mut elicit_rx,
                &mut tui_elicit_rx,
                &mut queued,
            )
            .await
    }};
}

#[tokio::test]
async fn the_help_page_opens_from_its_key() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    let mut ui_state = codape_ui::state::UiState::new();
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();

    press_key!(&mut repl, &mut ui_state, &mut live, &mut vim, alt('h'));

    match ui_state.overlays.top() {
        Some(codape_ui::overlay::Overlay::Detail { title, body, .. }) => {
            assert_eq!(title, "Help");
            // The page is generated from the live table, so the default
            // keystroke has to appear in it rather than only the sentence.
            assert!(body.contains("ctrl+g"), "{body}");
            assert!(body.contains("built-in defaults"), "{body}");
        }
        other => panic!("expected the help page, got {other:?}"),
    }
}

#[tokio::test]
async fn the_rewind_list_numbers_the_engines_messages_not_the_drawn_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    {
        let engine = repl.host.session.engine.as_mut().expect("engine");
        let mut session = engine.session().clone();
        session.messages = vec![
            codape_core::types::Message::user("first prompt"),
            codape_core::types::Message::assistant("first answer"),
            codape_core::types::Message::user("second prompt"),
        ];
        engine.set_session(session);
    }
    let mut ui_state = codape_ui::state::UiState::new();
    // A notice the session drew but never sent. It is not a rewind target,
    // and numbering from it would shift every number by one.
    ui_state.messages.push(codape_ui::message_list::Message {
        role: codape_ui::message_list::MessageRole::System,
        content: "notice".into(),
        tool_name: None,
        streaming: false,
        folded: false,
        image: None,
    });
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();

    press_key!(&mut repl, &mut ui_state, &mut live, &mut vim, alt('r'));
    let picker = match ui_state.overlays.top() {
        Some(codape_ui::overlay::Overlay::List(picker)) => picker,
        other => panic!("expected the rewind list, got {other:?}"),
    };
    assert_eq!(
        picker.items.len(),
        3,
        "the list must be the engine's three messages, not the drawn one"
    );
    // Newest first: rewinding to the third message removes nothing, which
    // is what makes it the sensible first row.
    assert_eq!(picker.items[0].key, "3");
    assert_eq!(picker.items[2].key, "1");

    // Down then Enter accepts message 2 and truncates the session there.
    press_key!(
        &mut repl,
        &mut ui_state,
        &mut live,
        &mut vim,
        press(KeyCode::Down)
    );
    press_key!(
        &mut repl,
        &mut ui_state,
        &mut live,
        &mut vim,
        press(KeyCode::Enter)
    );
    assert!(ui_state.overlays.top().is_none(), "the list stayed open");
    let engine = repl.host.session.engine.as_ref().expect("engine");
    assert_eq!(engine.session().messages.len(), 2);
}

/// The newest row is the one the highlight starts on, and its number is the
/// message count — so the list's default choice is a rewind to where the
/// session already is. That has to succeed and remove nothing; it used to
/// be rejected as "message not found", which made pressing Enter on the
/// opening row always fail.
#[tokio::test]
async fn accepting_the_newest_rewind_row_removes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    {
        let engine = repl.host.session.engine.as_mut().expect("engine");
        let mut session = engine.session().clone();
        session.messages = vec![
            codape_core::types::Message::user("first prompt"),
            codape_core::types::Message::assistant("first answer"),
        ];
        engine.set_session(session);
    }
    let mut ui_state = codape_ui::state::UiState::new();
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();

    press_key!(&mut repl, &mut ui_state, &mut live, &mut vim, alt('r'));
    let picker = match ui_state.overlays.top() {
        Some(codape_ui::overlay::Overlay::List(picker)) => picker,
        other => panic!("expected the rewind list, got {other:?}"),
    };
    assert_eq!(picker.items[0].key, "2", "the newest row is the count");

    // Enter on the opening row: no error, no truncation.
    press_key!(
        &mut repl,
        &mut ui_state,
        &mut live,
        &mut vim,
        press(KeyCode::Enter)
    );
    assert!(ui_state.overlays.top().is_none(), "the list stayed open");
    let engine = repl.host.session.engine.as_ref().expect("engine");
    assert_eq!(
        engine.session().messages.len(),
        2,
        "a rewind to the current message changed the session"
    );
    let last = ui_state
        .messages
        .messages
        .last()
        .map(|message| message.content.clone())
        .unwrap_or_default();
    assert!(
        last.contains("Rewound to message 2") && last.contains("0 messages removed"),
        "the newest row reported something other than a no-op: {last}"
    );
}

#[tokio::test]
async fn a_modal_list_takes_typing_before_the_input_line() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    let mut ui_state = codape_ui::state::UiState::new();
    ui_state.input.text = "draft".into();
    ui_state.overlays.push(codape_ui::overlay::Overlay::List(
        codape_session::session_lists::theme_rows(
            &["dark".to_string(), "light".to_string()],
            "dark",
        ),
    ));
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();

    for c in "lig".chars() {
        press_key!(
            &mut repl,
            &mut ui_state,
            &mut live,
            &mut vim,
            press(KeyCode::Char(c))
        );
    }
    match ui_state.overlays.top() {
        Some(codape_ui::overlay::Overlay::List(picker)) => {
            assert_eq!(picker.query, "lig");
            assert_eq!(picker.visible().len(), 1, "the list did not narrow");
        }
        other => panic!("the list closed: {other:?}"),
    }
    assert_eq!(ui_state.input.text, "draft", "the query reached the line");

    // Esc closes it and leaves the line alone, the way Esc closes every
    // other modal.
    press_key!(
        &mut repl,
        &mut ui_state,
        &mut live,
        &mut vim,
        press(KeyCode::Esc)
    );
    assert!(
        ui_state.overlays.top().is_none(),
        "Esc did not close the list"
    );
    assert_eq!(ui_state.input.text, "draft");
}

#[tokio::test]
async fn an_opener_does_not_stack_a_list_on_an_open_overlay() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    let mut ui_state = codape_ui::state::UiState::new();
    ui_state
        .overlays
        .push(codape_ui::overlay::Overlay::Confirm {
            message: "Run it?".into(),
        });
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();

    let depth = ui_state.overlays.len();
    press_key!(&mut repl, &mut ui_state, &mut live, &mut vim, alt('r'));
    assert_eq!(
        ui_state.overlays.len(),
        depth,
        "a list was pushed over a confirmation"
    );
}

#[test]
fn a_row_preview_takes_the_first_line_and_clips_on_a_character_boundary() {
    assert_eq!(truncate_for_row("hello\nsecond", 48), "hello");
    assert_eq!(
        truncate_for_row("\n\n   spaced   \nrest", 48),
        "spaced",
        "blank lines are skipped, and the line is trimmed"
    );
    assert_eq!(
        truncate_for_row("абвгдеёжз", 4),
        "абвг…",
        "clipping counts characters, not bytes"
    );
    assert_eq!(
        truncate_for_row("short", 48),
        "short",
        "no ellipsis when it fits"
    );
}

/// The command prints the live table, its provenance, and the problems it
/// found — the three things a person needs to explain why a key does not
/// do what they wrote.
#[test]
fn keybindings_command_prints_the_table_and_its_sources() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    let defaults = repl.handle_keybindings_command();
    assert!(defaults.contains("built-in defaults only"), "{defaults}");
    assert!(defaults.contains("ctrl+o"), "{defaults}");
    assert!(defaults.contains("app:toggleToolOutput"), "{defaults}");
    assert!(defaults.contains("HistorySearch"), "{defaults}");

    repl.ui.keybinding_sources = vec![std::path::PathBuf::from("/tmp/keybindings.json")];
    repl.ui.keybinding_notes = vec!["Global: \"ctl+j\" is not a modifier".into()];
    let reported = repl.handle_keybindings_command();
    assert!(reported.contains("/tmp/keybindings.json"), "{reported}");
    assert!(reported.contains("1 problem(s)"), "{reported}");
    assert!(reported.contains("not a modifier"), "{reported}");
}

#[tokio::test]
async fn an_attached_picture_reaches_the_transcript_and_the_turn() {
    // The picture path has two halves that can silently disagree: the
    // transcript row is what the person sees, and `pending_images` is what
    // the engine sends. Draining one without the other leaves either a
    // blank row or a turn that sends bytes nobody was shown.
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());

    let block = codape_core::types::ImageBlock {
        media_type: "image/png".into(),
        data: "iVBORw0KGgo=".into(),
    };
    repl.host.session.effects.pending_images.push(block);

    let mut ui_state = codape_ui::state::UiState::new();
    let mut thinking = false;
    let mut phase = InteractivePhase::Idle;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    repl.process_tui_input(
        "what is wrong with this",
        &mut ui_state,
        &mut thinking,
        &mut phase,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    );

    let picture = ui_state
        .messages
        .messages
        .iter()
        .find(|message| message.image.is_some())
        .expect("the attached picture has no transcript row");
    assert_eq!(picture.content, "[image: image/png]");
    assert_eq!(picture.role, codape_ui::message_list::MessageRole::User);
    // The turn took the bytes and cleared the slot, so a retry does not
    // send the same screenshot twice. Drawing the row must not be what
    // emptied it: the transcript push happens before the turn is built.
    assert!(
        repl.host.session.effects.pending_images.is_empty(),
        "the turn did not take the attached picture"
    );
}

#[tokio::test]
async fn a_bang_line_never_becomes_a_turn_and_a_bare_bang_is_a_usage_error() {
    // The routing decision: `!` never reaches a slash command or the
    // model, and a bare `!` is a usage error rather than a turn. Both
    // assertions drive the real submit path; asserting on
    // `trim_start_matches` alone would only test the standard library.
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    allow_the_shell_tool(&repl);

    let mut ui_state = codape_ui::state::UiState::new();
    let mut thinking = false;
    let mut phase = InteractivePhase::Idle;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    repl.process_tui_input(
        "!",
        &mut ui_state,
        &mut thinking,
        &mut phase,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    );
    assert!(
        ui_state
            .messages
            .messages
            .iter()
            .any(|message| message.content.contains("Usage: !")),
        "a bare `!` should say how to use it: {:?}",
        ui_state.messages.messages
    );
    assert!(queued.is_empty(), "a bare `!` queued a turn");
    assert!(!thinking, "a bare `!` started a query");

    repl.process_tui_input(
        "!echo hello",
        &mut ui_state,
        &mut thinking,
        &mut phase,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    );
    assert!(queued.is_empty(), "`!` text reached the model as a prompt");
    assert!(
        ui_state
            .messages
            .messages
            .iter()
            .any(|message| message.content.contains("$ echo hello")),
        "the command was not echoed as a tool call: {:?}",
        ui_state.messages.messages
    );
}

/// Allow the shell tool outright, so a `!` command runs instead of
/// asking. `Bash` is a dangerous tool with no rules, which by default
/// means "ask" on every call.
fn allow_the_shell_tool(repl: &ReplLoop) {
    let checker = repl
        .host
        .session
        .engine
        .as_ref()
        .expect("engine")
        .permission_checker();
    checker
        .lock()
        .unwrap()
        .add_rule(codape_core::permissions::PermissionRule {
            tool_name: codape_tools::platform_shell_tool().into(),
            action: codape_core::permissions::PermissionAction::Allow,
            paths: Vec::new(),
            description: "shell allowed for the test".into(),
        })
        .unwrap();
}

#[tokio::test]
async fn a_bang_command_runs_through_the_shell_tool_and_reports_its_output() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    allow_the_shell_tool(&repl);
    let mut ui_state = codape_ui::state::UiState::new();
    let mut thinking = false;
    let mut phase = InteractivePhase::Idle;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    repl.process_tui_input(
        "!echo bang-output",
        &mut ui_state,
        &mut thinking,
        &mut phase,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    );

    // The command row is added immediately; the output arrives from the
    // task the dispatcher ran it in.
    assert!(
        ui_state.messages.messages.iter().any(|message| {
            message.role == codape_ui::message_list::MessageRole::ToolCall
                && message.content.contains("$ echo bang-output")
        }),
        "no command row: {:?}",
        ui_state.messages.messages
    );
    assert!(!thinking, "a `!` command must not start a turn");

    // Drain the result the way the event loop would.
    let mut rx = repl.shell_results.rx.take().expect("shell receiver");
    let result = tokio::time::timeout(std::time::Duration::from_secs(20), rx.recv())
        .await
        .expect("the command did not finish")
        .expect("the result channel closed");
    assert!(!result.is_error, "{:?}", result.output);
    repl.apply_shell_result(result, &mut ui_state);
    assert!(
        ui_state.messages.messages.iter().any(|message| {
            message.role == codape_ui::message_list::MessageRole::ToolResult
                && message.content.contains("bang-output")
        }),
        "output missing: {:?}",
        ui_state.messages.messages
    );
}

#[tokio::test]
async fn a_bang_command_in_plan_mode_is_refused_not_run() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    let checker = repl
        .host
        .session
        .engine
        .as_ref()
        .expect("engine")
        .permission_checker();
    checker
        .lock()
        .unwrap()
        .set_mode(codape_core::permissions::PermissionMode::Plan);

    let mut ui_state = codape_ui::state::UiState::new();
    let mut thinking = false;
    let mut phase = InteractivePhase::Idle;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    repl.process_tui_input(
        "!rm -rf /tmp/should-not-run",
        &mut ui_state,
        &mut thinking,
        &mut phase,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    );

    assert!(
        ui_state
            .messages
            .messages
            .iter()
            .any(|message| message.content.contains("Not run:")),
        "a plan-mode refusal was not reported: {:?}",
        ui_state.messages.messages
    );
    assert!(repl.host.permissions.pending_shell_command.is_none());
}

#[tokio::test]
async fn typing_an_at_mention_opens_the_completion_list() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::write(tmp.path().join("src/lib.rs"), "fn main() {}").unwrap();
    let mut repl = repl_with_keys(tmp.path());
    let mut ui_state = codape_ui::state::UiState::new();
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();
    let mut thinking = false;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    for c in "@src/li".chars() {
        repl.handle_key_event(
            press(KeyCode::Char(c)),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
    }
    let Some(codape_ui::overlay::Overlay::FileMention { query, files, .. }) =
        ui_state.overlays.top()
    else {
        panic!("no mention palette: {:?}", ui_state.overlays.top());
    };
    assert_eq!(query, "src/li");
    assert_eq!(files, &vec!["src/lib.rs".to_string()]);

    // Tab inserts the highlighted path and closes the list.
    repl.handle_key_event(
        press(KeyCode::Tab),
        &mut ui_state,
        &mut live,
        &mut vim,
        &mut thinking,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    )
    .await;
    assert!(ui_state.overlays.top().is_none(), "the list stayed open");
    assert_eq!(ui_state.input.text, "@src/lib.rs ");
}

#[test]
fn replace_mention_swaps_the_whole_token() {
    assert_eq!(
        replace_mention("read @src/li now", 12, "src/lib.rs"),
        "read @src/lib.rs now"
    );
    // The cursor inside a long token does not leave a tail behind.
    assert_eq!(
        replace_mention("@src/main.rs", 5, "src/main.rs"),
        "@src/main.rs "
    );
    // Text after the token is trimmed of the space it started with.
    assert_eq!(
        replace_mention("@a.txt and more", 6, "b.txt"),
        "@b.txt and more"
    );
}

#[test]
fn a_built_in_output_style_applies_even_with_no_plugins() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let settings = tmp.path().join("settings.json");
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    assert!(repl.host.plugins.output_styles.is_empty());

    let listing = repl.handle_output_style_command_at(&[], &settings);
    for name in ["default", "explanatory", "learning"] {
        assert!(listing.contains(name), "{name} missing from: {listing}");
    }

    let applied = repl.handle_output_style_command_at(&["explanatory".to_string()], &settings);
    assert!(applied.contains("applied"), "{applied}");
    let prompt = repl
        .host
        .session
        .effects
        .output_style_text
        .clone()
        .expect("no prompt was applied");
    assert_eq!(
        prompt,
        crate::output_styles::built_in("explanatory")
            .unwrap()
            .prompt
    );

    // An unknown name lists what is available rather than applying.
    repl.host.session.effects.output_style_text = None;
    let unknown = repl.handle_output_style_command_at(&["nope".to_string()], &settings);
    assert!(unknown.contains("No output style named"), "{unknown}");
    assert!(repl.host.session.effects.output_style_text.is_none());
}

#[test]
fn a_plugin_style_shadows_the_built_in_of_the_same_name() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let settings = tmp.path().join("settings.json");
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.host.plugins.output_styles = vec![(
        "default".to_string(),
        serde_json::json!({ "prompt": "plugin prompt" }),
    )];

    let applied = repl.handle_output_style_command_at(&["default".to_string()], &settings);
    assert!(applied.contains("applied"), "{applied}");
    assert_eq!(
        repl.host.session.effects.output_style_text.as_deref(),
        Some("plugin prompt"),
        "the built-in replaced the plugin's copy"
    );
}

/// The name is persisted, not the prompt text: a plugin that revises its
/// style then reaches the next session, and a settings file that pinned
/// the resolved text could never be updated by anyone but a hand edit.
#[test]
fn applying_a_style_records_its_name_for_the_next_session() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let settings = tmp.path().join("settings.json");
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

    let applied = repl.handle_output_style_command_at(&["learning".to_string()], &settings);
    assert!(applied.contains("Saved to settings.json"), "{applied}");

    let written: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&settings).expect("settings.json was not written"),
    )
    .expect("settings.json is not JSON");
    assert_eq!(written["output_style"], "learning");
    assert!(
        !written.to_string().contains("Treat the person as"),
        "the prompt text was persisted instead of the name: {written}"
    );
}

/// A name typed in another case resolves to the canonical spelling, so the
/// persisted value is one the next start's lookup finds.
#[test]
fn a_style_applied_in_another_case_persists_its_canonical_name() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let settings = tmp.path().join("settings.json");
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

    repl.handle_output_style_command_at(&["EXPLANATORY".to_string()], &settings);

    let written: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&settings).expect("settings.json was not written"),
    )
    .expect("settings.json is not JSON");
    assert_eq!(written["output_style"], "explanatory");
}

/// The other settings in the file survive the write. A read-modify-write
/// that replaced the document would silently delete them.
#[test]
fn recording_a_style_leaves_the_other_settings_alone() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let settings = tmp.path().join("settings.json");
    std::fs::write(
        &settings,
        serde_json::json!({ "model": "opus", "vim_mode": true }).to_string(),
    )
    .expect("seed settings.json");
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

    repl.handle_output_style_command_at(&["default".to_string()], &settings);

    let written: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&settings).expect("settings.json was not written"),
    )
    .expect("settings.json is not JSON");
    assert_eq!(written["output_style"], "default");
    assert_eq!(written["model"], "opus", "an unrelated setting was lost");
    assert_eq!(written["vim_mode"], true, "an unrelated setting was lost");
}

/// The file `/style` writes has to load again: a key outside
/// `KNOWN_SETTINGS_FIELDS` rejects the whole file, which would cost the
/// person every setting rather than just the redundant one.
#[test]
fn the_settings_file_style_writes_still_loads() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let settings = tmp.path().join("settings.json");
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.handle_output_style_command_at(&["explanatory".to_string()], &settings);

    let loaded = codape_config::settings::ConfigService::new(settings.clone(), None)
        .load_user_config()
        .expect("the file /style wrote is rejected at the next load")
        .expect("the file /style wrote was not read back");
    assert_eq!(loaded.output_style.as_deref(), Some("explanatory"));
}

#[test]
fn a_startup_style_is_applied_as_the_appended_prompt() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_startup_output_style(Some("learning".to_string()));
    assert_eq!(
        repl.host.session.effects.output_style_text.as_deref(),
        crate::output_styles::built_in("learning").map(|style| style.prompt),
        "the persisted style did not reach the system prompt"
    );
}

/// A style and a `--append-system-prompt` are independent, so both reach
/// the turn. The precedence between them is the caller's decision, not a
/// property of the storage: `/style` typed mid-session applies regardless.
#[test]
fn a_style_and_an_append_flag_both_reach_the_request() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_append_system_prompt(Some("--append-system-prompt text".into()));
    repl.with_startup_output_style(Some("learning".to_string()));

    let composed = repl
        .host
        .composed_append_prompt()
        .expect("nothing composed");
    let style = crate::output_styles::built_in("learning")
        .map(|style| style.prompt)
        .expect("learning is a built-in");
    assert!(
        composed.starts_with("--append-system-prompt text"),
        "the explicit flag must come first: {composed}"
    );
    assert!(
        composed.contains(style),
        "the style was dropped: {composed}"
    );
}

/// A style a plugin has since removed is the ordinary way a persisted name
/// stops resolving. The session starts with no style text rather than with
/// a broken one, and nothing is reported.
#[test]
fn a_persisted_style_that_no_longer_resolves_is_dropped() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_startup_output_style(Some("a-plugin-that-was-uninstalled".to_string()));
    assert!(repl.host.session.effects.output_style_text.is_none());
}

/// Headless used to assign the operating note to the append slot *before*
/// the persisted style was applied, so the guard in
/// `with_startup_output_style` saw a value and dropped the style on every
/// non-interactive run. The two now live in separate slots and are joined
/// at submit time.
#[test]
fn a_system_note_and_a_style_both_reach_the_request() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_startup_output_style(Some("learning".to_string()));
    repl.with_system_note("Operating mode: non-interactive.".to_string());

    let text = repl
        .host
        .composed_append_prompt()
        .expect("neither the style nor the note survived");
    assert!(
        text.starts_with(
            crate::output_styles::built_in("learning")
                .map(|style| style.prompt)
                .expect("learning is a built-in")
        ),
        "the note displaced the style: {text}"
    );
    assert!(
        text.ends_with("Operating mode: non-interactive."),
        "the note was not appended: {text}"
    );
}

/// `/style` typed mid-session used to assign the append slot, erasing an
/// `--append-system-prompt` the run had been started with.
#[test]
fn applying_a_style_mid_session_keeps_the_append_flag() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let settings = tmp.path().join("settings.json");
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_append_system_prompt(Some("EXPLICIT-FLAG-TEXT".into()));
    repl.handle_output_style_command_at(&["learning".to_string()], &settings);

    let composed = repl
        .host
        .composed_append_prompt()
        .expect("nothing composed");
    assert!(
        composed.contains("EXPLICIT-FLAG-TEXT"),
        "the explicit flag was erased by /style: {composed}"
    );
    assert!(
        composed.contains(
            crate::output_styles::built_in("learning")
                .map(|style| style.prompt)
                .expect("learning is a built-in")
        ),
        "the style was not applied: {composed}"
    );
}

/// With nothing else to keep, the note is the whole appended prompt — and
/// it must not arrive wrapped in a separator.
#[test]
fn a_system_note_alone_is_the_whole_appended_prompt() {
    let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
    repl.with_system_note("Operating mode: non-interactive.".to_string());
    assert_eq!(
        repl.host.composed_append_prompt().as_deref(),
        Some("Operating mode: non-interactive.")
    );
}

#[test]
fn shell_approval_matches_the_bash_tool_decision() {
    use codape_core::permissions::{PermissionChecker, PermissionMode, PermissionRule};

    // Default: the shell is a dangerous tool with no rules, so even a
    // benign command asks. A `!` command must inherit that, not bypass it.
    let checker = PermissionChecker::new(PermissionMode::Default);
    assert!(shell_command_needs_approval(&checker, "echo hi", "Bash").is_some());

    // An allow rule is what makes it run without asking.
    let mut allowed = PermissionChecker::new(PermissionMode::Default);
    allowed
        .add_rule(PermissionRule {
            tool_name: "Bash".into(),
            action: codape_core::permissions::PermissionAction::Allow,
            paths: Vec::new(),
            description: String::new(),
        })
        .unwrap();
    assert!(shell_command_needs_approval(&allowed, "echo hi", "Bash").is_none());

    // Plan mode refuses a mutating command outright.
    let plan = PermissionChecker::new(PermissionMode::Plan);
    assert!(
        shell_command_needs_approval(&plan, "rm -rf build", "Bash").is_some(),
        "plan mode allowed a mutating shell command"
    );

    // A configured deny rule wins even over a whole-tool allow.
    let mut deny = PermissionChecker::new(PermissionMode::Default);
    deny.add_rule(PermissionRule {
        tool_name: "Bash".into(),
        action: codape_core::permissions::PermissionAction::Deny,
        paths: vec!["rm*".into()],
        description: "rm is denied".into(),
    })
    .unwrap();
    assert!(shell_command_needs_approval(&deny, "rm -rf build", "Bash").is_some());
}

#[tokio::test]
async fn a_bang_command_that_needs_approval_waits_for_a_yes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut repl = repl_with_keys(tmp.path());
    let mut ui_state = codape_ui::state::UiState::new();
    let mut thinking = false;
    let mut phase = InteractivePhase::Idle;
    let mut query_done_rx = None;
    let mut elicit_rx = None;
    let mut tui_elicit_rx = None;
    let mut queued = std::collections::VecDeque::new();

    repl.process_tui_input(
        "!echo needs-approval",
        &mut ui_state,
        &mut thinking,
        &mut phase,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    );
    assert!(
        matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::Confirm { .. })
        ),
        "no confirmation: {:?}",
        ui_state.overlays.top()
    );
    assert_eq!(
        repl.host.permissions.pending_shell_command.as_deref(),
        Some("echo needs-approval")
    );

    // Answering yes runs it; answering no drops it without running.
    let mut live = InteractiveLive::new();
    let mut vim = codape_ui::vim::VimState::new_insert();
    repl.handle_key_event(
        press(KeyCode::Char('y')),
        &mut ui_state,
        &mut live,
        &mut vim,
        &mut thinking,
        &mut query_done_rx,
        &mut elicit_rx,
        &mut tui_elicit_rx,
        &mut queued,
    )
    .await;
    assert!(repl.host.permissions.pending_shell_command.is_none());
    let mut rx = repl.shell_results.rx.take().expect("shell receiver");
    let result = tokio::time::timeout(std::time::Duration::from_secs(20), rx.recv())
        .await
        .expect("the approved command did not finish")
        .expect("the result channel closed");
    assert!(result.output.contains("needs-approval"), "{result:?}");
}

/// The reasoning row ends with the stream that produced it.
///
/// A row left marked streaming keeps drawing dim, which is the renderer's
/// way of saying "still arriving". The answer row and the reasoning row
/// come from the same stream, so they have to finish together.
#[test]
fn finishing_a_turn_clears_the_reasoning_row_too() {
    use codape_ui::message_list::{Message, MessageRole};
    let mut ui_state = codape_ui::state::UiState::default();
    ui_state.messages.push(Message {
        role: MessageRole::Thinking,
        content: "weighing the options".into(),
        tool_name: None,
        streaming: true,
        folded: true,
        image: None,
    });
    ui_state.messages.push(Message {
        role: MessageRole::Assistant,
        content: "the answer".into(),
        tool_name: None,
        streaming: true,
        folded: false,
        image: None,
    });
    finish_streamed_rows(&mut ui_state);
    assert!(
        ui_state.messages.messages.iter().all(|m| !m.streaming),
        "a row is still marked streaming after the turn ended"
    );
}

/// The registry every session path starts from carries the handle-driven
/// replacements, not the builtins they stand in for.
///
/// `registry_with` is the one place that baseline is assembled, and the
/// handles are the part that has gone missing before: a served session kept
/// its own copy of this sequence and skipped `RuntimeToolHandles::install`,
/// so every call to one of these found no manager in `ToolContext.extra` and
/// failed. Comment the install out of `registry_with` and this test is what
/// should say so.
///
/// It executes the tool rather than asserting its name, because the name is
/// the same either way: `install` re-registers each tool under its own name,
/// and the replacement delegates `descriptor()`, `capabilities()` and its
/// rule exemptions to the original. The first draft of this test compared
/// name sets and passed against the broken version — fault injection is what
/// caught that, which is the point of running it.
///
/// It asserts the builder's contract, not that the two paths produce
/// identical registries: they do not. The REPL adds the agent, workflow and
/// plugin-LSP tools on top, and a served session adds none.
#[tokio::test]
async fn the_session_baseline_carries_the_handle_driven_tools() {
    let cwd = std::env::temp_dir();
    let mcp_slot: codape_session::runtime_tools::McpManagerSlot =
        Arc::new(std::sync::RwLock::new(None));
    let handles = RuntimeToolHandles::new(&cwd.to_string_lossy(), &mcp_slot);
    let registry = registry_with(&handles);

    let tool = registry
        .get_tool("TeamCreate")
        .expect("TeamCreate is missing from the session baseline");

    // An empty `extra` is the state a session would be in if it never wired a
    // manager: the builtin refuses every call, the replacement does not read
    // `extra` at all.
    let ctx = codape_tools::ToolContext {
        elicit_tx: None,
        path_verifier: None,
        execution_context: codape_tools::ExecutionContext::Normal,
        cwd: std::path::Path::new("/tmp"),
        extra: Arc::new(std::collections::HashMap::new()),
    };
    let outcome = tool
        .execute(
            codape_tools::ToolInput {
                call_id: "1".into(),
                name: "TeamCreate".into(),
                arguments: serde_json::json!({"name": "alpha"}),
            },
            ctx,
        )
        .await;

    if let Err(error) = &outcome {
        assert!(
            !format!("{error:?}").contains("team manager not available in this context"),
            "TeamCreate is the unwired builtin, not the session's replacement: {error:?}"
        );
    }
}
