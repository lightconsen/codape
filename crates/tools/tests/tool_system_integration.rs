//! Tool System integration tests — covering registry, executor, dispatcher,
//! cross-tool workflows, concurrency, caching, and sandbox policy.
//!
//! These tests correspond to the equivalence test plan Module 2:
//! 2.1-2.16 baseline tool verification, plus cross-cutting concerns.

use std::path::PathBuf;
use std::sync::Arc;

use codape_core::tool_executor::ToolExecutor;
use codape_tools::{
    ExecutionConfig, ExecutionContext, RegistryToolDispatcher, ToolCacheConfig,
    ToolExecutor as ToolsExecutor, ToolRegistry, register_builtin_tools,
};

// ═══════════════════════════════════════════════════════════════════════════
//  Helpers
// ═══════════════════════════════════════════════════════════════════════════

fn test_registry() -> Arc<ToolRegistry> {
    let mut reg = ToolRegistry::new();
    register_builtin_tools(&mut reg);
    Arc::new(reg)
}

fn test_dispatcher(cwd: PathBuf) -> RegistryToolDispatcher {
    let registry = test_registry();
    let config = ExecutionConfig {
        sandbox_enabled: false,
        ..Default::default()
    };

    let executor = Arc::new(ToolsExecutor::new(config));
    let mut dispatcher =
        RegistryToolDispatcher::new(registry, executor, ExecutionContext::Normal, cwd);
    dispatcher.set_sandbox_enabled(false);
    dispatcher
}

const fn tool_args(args: serde_json::Value) -> serde_json::Value {
    args
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.1 Read Tool — via dispatcher
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn read_tool_via_dispatcher_reads_file() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("test.txt");
    std::fs::write(&file, "hello world\nline two").unwrap();

    let dispatcher = test_dispatcher(tmp.path().to_path_buf());
    let outcome = dispatcher
        .execute(
            "tc-1",
            "Read",
            &tool_args(serde_json::json!({"file_path": "test.txt"})),
        )
        .await;

    assert!(!outcome.result.is_error);
    assert!(outcome.result.output.contains("hello world"));
}

#[tokio::test]
async fn read_tool_missing_file_returns_error() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());
    let outcome = dispatcher
        .execute(
            "tc-2",
            "Read",
            &tool_args(serde_json::json!({"file_path": "no_such_file.txt"})),
        )
        .await;

    assert!(outcome.result.is_error);
    assert!(
        outcome.result.output.contains("not found") || outcome.result.output.contains("failed")
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.2 Write Tool — via dispatcher
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn write_tool_via_dispatcher_creates_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());

    let outcome = dispatcher
        .execute(
            "tc-3",
            "Write",
            &tool_args(serde_json::json!({
                "file_path": "new.txt",
                "content": "hello"
            })),
        )
        .await;

    assert!(!outcome.result.is_error);
    assert!(tmp.path().join("new.txt").exists());
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("new.txt")).unwrap(),
        "hello"
    );
}

#[tokio::test]
async fn write_tool_creates_parent_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());

    let outcome = dispatcher
        .execute(
            "tc-4",
            "Write",
            &tool_args(serde_json::json!({
                "file_path": "a/b/c/deep.txt",
                "content": "nested"
            })),
        )
        .await;

    assert!(!outcome.result.is_error);
    assert!(tmp.path().join("a/b/c/deep.txt").exists());
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.3 Edit Tool — via dispatcher
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn edit_tool_via_dispatcher_replaces_string() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("edit.txt"), "hello world").unwrap();

    let dispatcher = test_dispatcher(tmp.path().to_path_buf());
    let outcome = dispatcher
        .execute(
            "tc-5",
            "Edit",
            &tool_args(serde_json::json!({
                "file_path": "edit.txt",
                "old_string": "hello",
                "new_string": "hi",
                "replace_all": false
            })),
        )
        .await;

    assert!(!outcome.result.is_error);
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("edit.txt")).unwrap(),
        "hi world"
    );
}

#[tokio::test]
async fn edit_tool_non_unique_string_errors() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("dup.txt"), "foo foo foo").unwrap();

    let dispatcher = test_dispatcher(tmp.path().to_path_buf());
    let outcome = dispatcher
        .execute(
            "tc-6",
            "Edit",
            &tool_args(serde_json::json!({
                "file_path": "dup.txt",
                "old_string": "foo",
                "new_string": "bar",
                "replace_all": false
            })),
        )
        .await;

    assert!(outcome.result.is_error);
    assert!(
        outcome.result.output.contains("replace_all") || outcome.result.output.contains("3 times")
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.4 Bash Tool — via dispatcher
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn bash_tool_via_dispatcher_runs_command() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());

    let outcome = dispatcher
        .execute(
            "tc-7",
            "Bash",
            &tool_args(serde_json::json!({"command": "echo hello"})),
        )
        .await;

    assert!(!outcome.result.is_error);
    assert!(outcome.result.output.contains("hello"));
    assert!(outcome.result.output.contains("Exit code: 0"));
}

#[tokio::test]
async fn bash_tool_exit_code_captured() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());

    let outcome = dispatcher
        .execute(
            "tc-8",
            "Bash",
            &tool_args(serde_json::json!({"command": "exit 7"})),
        )
        .await;

    assert!(!outcome.result.is_error);
    assert!(outcome.result.output.contains("Exit code: 7"));
}

#[tokio::test]
async fn bash_tool_stderr_included() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());

    let outcome = dispatcher
        .execute(
            "tc-9",
            "Bash",
            &tool_args(serde_json::json!({"command": "echo err_msg >&2"})),
        )
        .await;

    assert!(!outcome.result.is_error);
    assert!(outcome.result.output.contains("err_msg"));
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.5 Glob Tool — via dispatcher
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn glob_tool_via_dispatcher_matches_files() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("a.rs"), "").unwrap();
    std::fs::write(tmp.path().join("b.rs"), "").unwrap();
    std::fs::write(tmp.path().join("readme.md"), "").unwrap();

    let dispatcher = test_dispatcher(tmp.path().to_path_buf());
    let outcome = dispatcher
        .execute(
            "tc-10",
            "Glob",
            &tool_args(serde_json::json!({
                "pattern": "*.rs",
                "path": tmp.path().to_str().unwrap()
            })),
        )
        .await;

    assert!(!outcome.result.is_error);
    assert!(outcome.result.output.contains("a.rs"));
    assert!(outcome.result.output.contains("b.rs"));
    assert!(!outcome.result.output.contains("readme.md"));
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.6 Grep Tool — via dispatcher
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn grep_tool_via_dispatcher_finds_pattern() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("src.txt"),
        "hello world\nfoo bar\nhello again",
    )
    .unwrap();

    let dispatcher = test_dispatcher(tmp.path().to_path_buf());
    let outcome = dispatcher
        .execute(
            "tc-11",
            "Grep",
            &tool_args(serde_json::json!({
                "pattern": "hello",
                "path": tmp.path().to_str().unwrap()
            })),
        )
        .await;

    assert!(!outcome.result.is_error);
    assert!(outcome.result.output.contains("hello world"));
    assert!(outcome.result.output.contains("hello again"));
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.7 Cross-tool workflow: Write then Read
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn cross_tool_write_then_read() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());

    // Write
    let write_outcome = dispatcher
        .execute(
            "tc-12",
            "Write",
            &tool_args(serde_json::json!({
                "file_path": "workflow.txt",
                "content": "workflow content"
            })),
        )
        .await;
    assert!(!write_outcome.result.is_error);

    // Read back
    let read_outcome = dispatcher
        .execute(
            "tc-13",
            "Read",
            &tool_args(serde_json::json!({"file_path": "workflow.txt"})),
        )
        .await;
    assert!(!read_outcome.result.is_error);
    assert!(read_outcome.result.output.contains("workflow content"));
}

#[tokio::test]
async fn cross_tool_write_edit_read() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());

    // Write
    dispatcher
        .execute(
            "tc-14a",
            "Write",
            &tool_args(serde_json::json!({
                "file_path": "edit_chain.txt",
                "content": "original text"
            })),
        )
        .await;

    // Edit
    dispatcher
        .execute(
            "tc-14b",
            "Edit",
            &tool_args(serde_json::json!({
                "file_path": "edit_chain.txt",
                "old_string": "original",
                "new_string": "modified",
                "replace_all": false
            })),
        )
        .await;

    // Read
    let read_outcome = dispatcher
        .execute(
            "tc-14c",
            "Read",
            &tool_args(serde_json::json!({"file_path": "edit_chain.txt"})),
        )
        .await;

    assert!(!read_outcome.result.is_error);
    assert!(read_outcome.result.output.contains("modified text"));
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.8 Tool property validation across registry
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn registry_tools_have_valid_descriptors() {
    let registry = test_registry();
    let descriptors = registry.all_descriptors();
    assert!(!descriptors.is_empty(), "registry should have tools");

    for desc in &descriptors {
        assert!(!desc.name.is_empty(), "tool name must not be empty");
        assert!(
            desc.input_schema.get("type").is_some(),
            "{}: input_schema missing type",
            desc.name
        );
    }
}

/// Every builtin tool's three capability flags, in one table.
///
/// The flags decide real behaviour: `is_read_only` gates plan mode,
/// `is_concurrency_safe` decides whether two calls may overlap, and
/// `requires_approval` decides whether a call is asked about at all. They used
/// to be asserted for a handful of tools; a tool whose descriptor drifts goes
/// unnoticed. The table also fails when a registered tool is missing from it,
/// so adding a tool means deciding its three flags.
#[test]
fn every_builtin_tool_declares_its_attributes() {
    // name, is_read_only, is_concurrency_safe, requires_approval
    const MATRIX: &[(&str, bool, bool, bool)] = &[
        ("Agent", false, false, false),
        ("AskUserQuestion", true, false, false),
        ("Bash", false, false, false),
        ("Brief", true, true, false),
        ("Config", false, false, false),
        ("CronCreate", false, false, false),
        ("CronDelete", false, false, false),
        ("CronList", true, true, false),
        ("CurrentDir", true, true, false),
        ("Edit", false, false, false),
        ("EnterPlanMode", true, true, false),
        ("EnterWorktree", false, false, true),
        ("ExitPlanMode", true, true, false),
        ("ExitWorktree", false, false, true),
        ("GetMcpPrompt", true, true, false),
        ("Glob", true, true, false),
        ("Grep", true, true, false),
        ("JobKill", false, false, false),
        ("JobList", true, true, false),
        ("JobOutput", true, true, false),
        ("LSP", false, false, true),
        ("ListDir", true, true, false),
        ("ListMcpPrompts", true, true, false),
        ("ListMcpResources", true, true, false),
        ("McpAuth", false, false, false),
        ("NotebookEdit", false, false, false),
        ("REPL", true, true, false),
        ("Read", true, true, false),
        ("ReadMcpResource", true, true, false),
        ("RemoteTrigger", false, false, false),
        ("SendMessage", false, false, false),
        ("Skill", true, true, false),
        ("Sleep", false, true, false),
        ("StructuredOutput", true, true, false),
        ("SyntheticOutput", true, true, false),
        ("TaskCreate", false, false, false),
        ("TaskGet", true, true, false),
        ("TaskList", true, true, false),
        ("TaskOutput", true, true, false),
        ("TaskStop", false, false, false),
        ("TaskUpdate", false, false, false),
        ("TeamCreate", false, false, false),
        ("TeamDelete", false, false, true),
        ("TodoWrite", false, false, false),
        ("ToolSearch", true, true, false),
        ("WebFetch", true, true, false),
        ("WebSearch", true, true, false),
        ("Write", false, false, false),
        ("chrome_click", false, false, true),
        ("chrome_execute_js", false, false, true),
        ("chrome_get_content", true, false, false),
        ("chrome_list_tabs", true, true, false),
        ("chrome_navigate", false, false, false),
        ("chrome_screenshot", true, false, false),
        ("chrome_scroll", false, false, false),
        ("chrome_type", false, false, true),
        ("chrome_wait_for_load", true, false, false),
    ];

    // Registered for tests and debugging, so never advertised, but still
    // callable — and still subject to the same flag decisions.
    const INTERNAL: &[(&str, bool, bool, bool)] =
        &[("echo", false, true, false), ("noop", true, true, false)];

    let registry = test_registry();
    let descriptors = registry.all_descriptors();
    let mut seen: Vec<&str> = Vec::new();
    for (name, read_only, concurrency_safe, requires_approval) in MATRIX {
        let desc = descriptors
            .iter()
            .find(|desc| desc.name == *name)
            .unwrap_or_else(|| panic!("{name} is registered but not in the matrix"));
        assert_eq!(desc.is_read_only, *read_only, "{name}: is_read_only");
        assert_eq!(
            desc.is_concurrency_safe, *concurrency_safe,
            "{name}: is_concurrency_safe"
        );
        assert_eq!(
            desc.requires_approval, *requires_approval,
            "{name}: requires_approval"
        );
        seen.push(name);
    }
    for desc in &descriptors {
        assert!(
            seen.contains(&desc.name.as_str()),
            "{} is registered but missing from the attribute matrix",
            desc.name
        );
    }
    for (name, read_only, concurrency_safe, requires_approval) in INTERNAL {
        let desc = registry
            .get_tool(name)
            .unwrap_or_else(|error| panic!("{name} is registered but not callable: {error}"))
            .descriptor();
        assert!(
            !descriptors.iter().any(|listed| listed.name == *name),
            "{name} is advertised, so it belongs in the matrix above"
        );
        assert_eq!(desc.is_read_only, *read_only, "{name}: is_read_only");
        assert_eq!(
            desc.is_concurrency_safe, *concurrency_safe,
            "{name}: is_concurrency_safe"
        );
        assert_eq!(
            desc.requires_approval, *requires_approval,
            "{name}: requires_approval"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.9 Tool error handling at dispatcher level
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn unknown_tool_returns_error() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());

    let outcome = dispatcher
        .execute("tc-15", "NonExistentTool", &serde_json::json!({}))
        .await;

    assert!(outcome.result.is_error);
    assert!(outcome.result.output.contains("not found"));
}

#[tokio::test]
async fn invalid_tool_input_returns_error() {
    let tmp = tempfile::tempdir().unwrap();
    let dispatcher = test_dispatcher(tmp.path().to_path_buf());

    // Read without required file_path
    let outcome = dispatcher
        .execute("tc-16", "Read", &serde_json::json!({}))
        .await;

    assert!(outcome.result.is_error);
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.10 Executor caching for read-only tools
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn read_only_tool_result_cached() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("cache.txt"), "cached content").unwrap();

    let config = ExecutionConfig {
        cache_config: ToolCacheConfig {
            enabled: true,
            ..Default::default()
        },
        ..ExecutionConfig::default()
    };
    let registry = test_registry();
    let executor = Arc::new(ToolsExecutor::new(config));
    let dispatcher = RegistryToolDispatcher::new(
        registry,
        executor,
        ExecutionContext::Normal,
        tmp.path().to_path_buf(),
    );

    // First call
    let outcome1 = dispatcher
        .execute(
            "tc-17a",
            "Read",
            &tool_args(serde_json::json!({"file_path": "cache.txt"})),
        )
        .await;
    assert!(!outcome1.result.is_error);

    // Modify the file. The result cache is opt-in and Read does not declare
    // itself cacheable — the old default cached this call, so a repeat after
    // the file changed returned the pre-edit content and the model concluded
    // its edit had not taken.
    std::fs::write(tmp.path().join("cache.txt"), "modified content").unwrap();

    let outcome2 = dispatcher
        .execute(
            "tc-17b",
            "Read",
            &tool_args(serde_json::json!({"file_path": "cache.txt"})),
        )
        .await;
    assert!(!outcome2.result.is_error);
    assert!(
        outcome2.result.output.contains("modified content"),
        "a file read must see the file as it is, not the five-minute-old cache"
    );
}

/// The capability declaration model: every builtin tool declares its
/// permission class, and the checker consumes it. A class that disagrees
/// with the checker's built-in tables would silently change behavior when
/// the tables are removed — the two must agree while both exist.
#[test]
fn declared_permission_classes_match_the_checker_tables() {
    use codape_core::permissions::{PermissionChecker, PermissionMode, ToolPermissionClass};

    let registry = test_registry();
    for name in [
        codape_tools::platform_shell_tool(),
        "Write",
        "Edit",
        "NotebookEdit",
        "LSP",
        "Read",
        "Grep",
        "Glob",
        "ListDir",
        "CurrentDir",
        "ToolSearch",
        "WebSearch",
        "WebFetch",
    ] {
        let declared = registry
            .get_tool(name)
            .expect("registered")
            .capabilities()
            .permission_class;
        let class = declared.unwrap_or_else(|| {
            panic!("{name} must declare its permission class (the audit's \u{a7}6.1)")
        });

        // The checker's own verdict, from the tables.
        let checker = PermissionChecker::new(PermissionMode::Default);
        let table_dangerous = checker.is_dangerous_tool(name);
        let table_read_only = checker.is_tool_read_only(name);
        let table_edits = checker.is_edit_tool(name);

        let expected = ToolPermissionClass {
            dangerous: table_dangerous,
            read_only: table_read_only,
            edits_paths: table_edits,
        };
        assert_eq!(
            class, expected,
            "{name}: the declaration and the checker tables disagree"
        );

        // The checker consults the declaration: an empty-table checker with
        // the class installed gives the same verdict as the table-carrying
        // checker.
        let mut bare = PermissionChecker::new(PermissionMode::Default);
        bare.set_permission_classes([(name.to_lowercase(), class)]);
        assert_eq!(
            bare.is_dangerous_tool(name),
            table_dangerous,
            "{name}: declaration must drive the checker"
        );
        assert_eq!(
            bare.is_tool_read_only(name),
            table_read_only,
            "{name}: declaration must drive the checker"
        );
        assert_eq!(
            bare.is_edit_tool(name),
            table_edits,
            "{name}: declaration must drive the checker"
        );
    }
}

/// Every tool whose descriptor says `requires_approval: true` is asked about
/// in Default mode.
///
/// `requires_approval` used to be a dead field: the checker judged tools by
/// its own hardcoded name tables, the only reader of the flag was the
/// AsyncAgent filter, and Chrome / Worktree / Team tools ran without a
/// prompt (the audit's P1-1). The registry now turns the flag into a
/// dangerous permission class for tools that did not declare one, and this
/// test holds the promise for every tool, declared or not.
#[test]
fn requires_approval_tools_are_asked_about_in_default_mode() {
    use codape_core::permissions::{PermissionChecker, PermissionMode};

    let registry = test_registry();
    let mut checker = PermissionChecker::new(PermissionMode::Default);
    checker.set_permission_classes(codape_tools::tool_permission_classes(&registry));
    let mut asked_about_any = false;
    for desc in registry.all_descriptors() {
        if !desc.requires_approval {
            continue;
        }
        asked_about_any = true;
        assert!(
            checker.is_dangerous_tool(&desc.name),
            "{}: requires_approval must map to Ask in Default mode",
            desc.name
        );
    }
    assert!(
        asked_about_any,
        "the registry ships tools that require approval; the table must not go empty"
    );
}

/// The cache is opt-in and the declaration matches the tool: fetching a URL
/// is a function of its arguments, reading a file is not.
#[test]
fn the_result_cache_opt_in_matches_the_tools() {
    let registry = test_registry();
    let caps = |name: &str| {
        registry
            .get_tool(name)
            .expect("the tool is registered")
            .capabilities()
    };
    assert!(
        !caps("Read").cacheable,
        "Read must not be cached: its answer is the file, which anything can \
         change underneath the cache"
    );
    assert!(
        !caps("Grep").cacheable && !caps("Glob").cacheable,
        "a listing is stale the moment a write lands"
    );
    assert!(
        caps("WebFetch").cacheable,
        "a URL's body is a function of its arguments; the cache is what makes \
         a repeat fetch cheap"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.11 Tool schema validation
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn all_registered_tools_have_input_output_schemas() {
    let registry = test_registry();
    for desc in registry.all_descriptors() {
        assert!(
            desc.input_schema.is_object() || desc.input_schema.is_object(),
            "{}: input_schema should be a JSON object",
            desc.name
        );
        assert!(
            desc.output_schema.is_object(),
            "{}: output_schema should be a JSON object",
            desc.name
        );
    }
}

#[test]
fn all_tool_names_are_unique_in_registry() {
    let registry = test_registry();
    let names: Vec<String> = registry.list_tools().into_iter().map(|(n, _)| n).collect();
    let unique_count = names
        .iter()
        .cloned()
        .collect::<std::collections::HashSet<_>>()
        .len();
    assert_eq!(
        unique_count,
        names.len(),
        "registry contains duplicate tool names"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.12 Sandbox policy integration
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn sandbox_denies_write_outside_allowed_paths() {
    let tmp = tempfile::tempdir().unwrap();
    // Build dispatcher with sandbox ENABLED
    let registry = test_registry();
    let executor = Arc::new(ToolsExecutor::new(ExecutionConfig::default()));
    let mut dispatcher = RegistryToolDispatcher::new(
        registry,
        executor,
        ExecutionContext::Normal,
        tmp.path().to_path_buf(),
    );

    // Set a sandbox config that only allows writes within tmp/allowed
    let sandbox = codape_core::sandbox::SandboxConfig {
        allowed_read_paths: vec![tmp.path().to_path_buf()],
        allowed_write_paths: vec![tmp.path().join("allowed")],
        allow_network: false,
        ..Default::default()
    };
    dispatcher.set_sandbox_override(Some(sandbox));

    // Writing to disallowed path should fail
    let outcome = dispatcher
        .execute(
            "tc-18",
            "Write",
            &tool_args(serde_json::json!({
                "file_path": tmp.path().join("disallowed").join("file.txt"),
                "content": "x"
            })),
        )
        .await;

    assert!(outcome.result.is_error);
    assert!(
        outcome.result.output.contains("permission denied")
            || outcome.result.output.contains("PermissionDenied")
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.13 Tool tier filtering
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn plan_mode_filters_to_read_only_tools() {
    let registry = test_registry();
    let names = registry.available_tool_names(ExecutionContext::PlanMode, true);

    // Write, Edit, Bash should not be available in plan mode
    assert!(!names.contains(&"Write".to_string()));
    assert!(!names.contains(&"Edit".to_string()));
    assert!(!names.contains(&"Bash".to_string()));

    // Read, Glob, Grep should be available
    assert!(names.contains(&"Read".to_string()));
    assert!(names.contains(&"Glob".to_string()));
    assert!(names.contains(&"Grep".to_string()));
}

#[test]
fn normal_mode_has_all_baseline_tools() {
    let registry = test_registry();
    let names = registry.available_tool_names(ExecutionContext::Normal, true);

    assert!(names.contains(&"Read".to_string()));
    assert!(names.contains(&"Write".to_string()));
    assert!(names.contains(&"Edit".to_string()));
    assert!(names.contains(&"Bash".to_string()));
    assert!(names.contains(&"Glob".to_string()));
    assert!(names.contains(&"Grep".to_string()));
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.14 Tool context allowlist filtering
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn context_allowlist_restricts_tools() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);

    let mut allowlist = std::collections::HashSet::new();
    allowlist.insert("Read".to_string());
    allowlist.insert("Glob".to_string());
    registry.set_context_allowlist(ExecutionContext::HeadlessSdk, allowlist);

    let names = registry.available_tool_names(ExecutionContext::HeadlessSdk, true);
    assert!(names.contains(&"Read".to_string()));
    assert!(names.contains(&"Glob".to_string()));
    assert!(!names.contains(&"Write".to_string()));
    assert!(!names.contains(&"Bash".to_string()));
}

// ═══════════════════════════════════════════════════════════════════════════
//  2.15 Registry deny rules
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn deny_rule_blocks_tool_availability() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    registry.add_deny_rule(codape_tools::ToolDenyRule::for_tools(vec!["Bash".into()]));

    let names = registry.available_tool_names(ExecutionContext::Normal, true);
    assert!(!names.contains(&"Bash".to_string()));
    assert!(names.contains(&"Read".to_string()));
}
