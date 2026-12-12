//! The session's lifecycle machinery around the REPL loop.
//!
//! The things that exist alongside a run rather than inside a turn: the
//! background-task and workflow runners, the hook and file watchers, the
//! snapshot writer and the transcript sink that outlive individual turns,
//! and the guards that mark whether a headless or TUI session is active.
//! Split out of the REPL monolith (§6.5).

use crate::mcp_elicitation::TuiElicitationRequest;
use anyhow::Result;
use codape_agents::manager::AgentManager;
use codape_core::elicitation::ElicitationHandler;
use codape_core::elicitation::{ElicitationResponse, ElicitationResult};
use codape_core::orchestrator::BackgroundFeatureKind;
use codape_core::types::Message;
use codape_memory::team_memory::TeamMemorySyncService;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// The orchestrator builds these before the REPL loop exists and wires
// them into the registry; keep them reachable at the `repl` path.
/// Result from a completed background task, delivered to the UI.
#[derive(Debug, Clone)]
pub struct BackgroundTaskResult {
    /// The task ID.
    pub id: String,
    /// Which background feature ran.
    pub kind: BackgroundFeatureKind,
    /// Whether it succeeded.
    pub success: bool,
    /// Output content (result text or error message).
    pub content: String,
}

/// Elicitation handler for the full-screen TUI.
///
/// This keeps clarification prompts inside the TUI state instead of writing
/// directly to stderr and corrupting the screen.
#[derive(Debug, Clone)]
pub struct TuiElicitationHandler {
    pub tx: tokio::sync::mpsc::Sender<TuiElicitationRequest>,
}

impl TuiElicitationHandler {
    pub const fn new(tx: tokio::sync::mpsc::Sender<TuiElicitationRequest>) -> Self {
        Self { tx }
    }
}

/// How a form field's type reads in the transcript.
pub const fn field_type_label(field: &codape_mcp::elicitation::FormField) -> &'static str {
    match field.field_type {
        codape_mcp::elicitation::FormFieldType::String => "text",
        codape_mcp::elicitation::FormFieldType::Integer => "integer",
        codape_mcp::elicitation::FormFieldType::Number => "number",
        codape_mcp::elicitation::FormFieldType::Boolean => "true/false",
    }
}

#[async_trait::async_trait]
impl ElicitationHandler for TuiElicitationHandler {
    async fn request(
        &self,
        questions: Vec<codape_core::elicitation::ElicitationQuestion>,
    ) -> ElicitationResult {
        let Some(question) = questions.first() else {
            return ElicitationResult::Cancelled;
        };

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let request = TuiElicitationRequest {
            prompt: question.question.clone(),
            form: None,
            response_tx,
        };

        if self.tx.send(request).await.is_err() {
            return ElicitationResult::Cancelled;
        }

        response_rx
            .await
            .map_or(ElicitationResult::Cancelled, |value| {
                let answer = value
                    .get("answer")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(ToString::to_string);

                answer.map_or(ElicitationResult::Cancelled, |other_text| {
                    ElicitationResult::Responded(ElicitationResponse {
                        request_id: question.header.clone(),
                        selected: Vec::new(),
                        other_text: Some(other_text),
                    })
                })
            })
    }
}

/// Handle for an active background task.
#[derive(Debug)]
pub struct BackgroundTask {
    /// Unique task ID.
    pub id: String,
    /// Feature kind.
    pub kind: BackgroundFeatureKind,
    /// Cancellation token — signal to abort the task.
    pub cancel_token: CancellationToken,
}

/// The REPL event loop — reads user input, executes commands or queries.
#[allow(missing_debug_implementations)]
/// Runs a workflow's agents through the session's agent manager.
///
/// A workflow spawns agents the same way the Agent tool does; what it adds is
/// being asked for them by a script, one at a time and in parallel.
pub struct WorkflowAgentRunner {
    pub manager: Arc<tokio::sync::Mutex<AgentManager>>,
    pub session_id: String,
    pub cwd: String,
}

#[async_trait::async_trait]
impl codape_workflow::AgentRunner for WorkflowAgentRunner {
    async fn run(
        &self,
        request: codape_workflow::AgentRequest,
    ) -> Result<codape_workflow::AgentOutput, String> {
        use codape_agents::manager::SpawnOptions;
        use codape_agents::types::{AgentType, Thoroughness};

        // A tool the agent was told not to use cannot be spelled here, so the
        // spawn is refused rather than run un-narrowed — the script asked for
        // something narrower than this can provide.
        if !request.disallowed_tools.is_empty() {
            return Err(format!(
                "this workflow asked to withhold {:?} from an agent, which this session cannot                  express; refusing the spawn rather than running it un-narrowed",
                request.disallowed_tools
            ));
        }

        let agent_type = match request.agent_type.as_deref() {
            Some("explore") => AgentType::Explore {
                thoroughness: Thoroughness::Medium,
            },
            Some("plan") => AgentType::Plan,
            Some("verification" | "verify") => AgentType::Verification,
            Some("claude_code_guide") => AgentType::ClaudeCodeGuide,
            _ => AgentType::GeneralPurpose,
        };

        let options = SpawnOptions {
            model_override: request.model.clone(),
            isolation: request.isolation.clone(),
            output_schema: request.schema.clone(),
            ..Default::default()
        };

        // The lock is held for the spawn only. Waiting under it turned the
        // workflow's `max_concurrent` into a serial queue — every runner
        // blocked every other one — and blocked the session's own stop and
        // SendMessage for the life of the agent, so a runaway child could not
        // be stopped.
        let (status_rx, output_file, transcript) = {
            let mut manager = self.manager.lock().await;
            let instance = manager
                .spawn_agent(
                    agent_type,
                    &request.prompt,
                    options,
                    &self.session_id,
                    &self.cwd,
                    0,
                )
                .await
                .map_err(|error| format!("could not start the agent: {error}"))?;
            let agent_id = instance.task_handle.id.clone();
            manager
                .completion_watch(&agent_id)
                .map_err(|error| format!("the agent did not finish: {error}"))?
        };

        let result = AgentManager::await_completion(status_rx, output_file, transcript)
            .await
            .map_err(|error| format!("the agent did not finish: {error}"))?;

        Ok(codape_workflow::AgentOutput {
            text: Some(result.output),
            tokens: result.token_usage.unwrap_or(0),
        })
    }
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// The Workflow tool, with its enablement decided per call.
///
/// `--betas` is applied in `ReplLoop::apply_cli_config`, after
/// `ReplLoop::with_engine` has built and shared the tool registry. The
/// registry is immutable once shared, so a plain `WorkflowTool` frozen its
/// `enabled` bit at construction and `--betas +workflow_scripts` could not
/// reach it. This wrapper keeps the bit shared: the descriptor (what the model
/// is offered) and the execute gate both read it, so the later overlay turns
/// the already-registered tool on without rebuilding the registry.
pub struct BetaGatedWorkflowTool {
    pub inner: codape_workflow::WorkflowTool,
    pub enabled: Arc<std::sync::atomic::AtomicBool>,
}

impl BetaGatedWorkflowTool {
    pub fn new(inner: codape_workflow::WorkflowTool) -> Self {
        Self {
            // The inner tool always accepts calls; the wrapper is the gate.
            inner: inner.with_enabled(true),
            enabled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// The shared named-script map, so plugin workflows can be added after
    /// the registry is built.
    pub fn named_script_map(
        &self,
    ) -> Arc<std::sync::RwLock<std::collections::HashMap<String, String>>> {
        self.inner.named_scripts()
    }

    pub fn enabled_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.enabled)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }
}

#[async_trait::async_trait]
impl codape_tools::Tool for BetaGatedWorkflowTool {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        let mut descriptor = self.inner.descriptor();
        descriptor.is_enabled = self.enabled.load(std::sync::atomic::Ordering::Relaxed);
        descriptor
    }

    async fn execute(
        &self,
        input: codape_tools::ToolInput,
        ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        if !self.enabled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(codape_tools::ToolError::InvalidInput {
                message: "workflow scripts are not enabled in this session — set \
                          --betas +workflow_scripts (or \
                          CODAPE_FEATURE_FLAGS=+workflow_scripts) to turn them on"
                    .to_string(),
            });
        }
        self.inner.execute(input, ctx).await
    }
}

/// Resolve the organization scope for org memory.
///
/// `CODAPE_ORG_ID` wins; otherwise the org id from the remote-managed
/// settings cache (written by the orchestrator's startup phase) is used. An
/// absent or blank value leaves org memory unconfigured rather than inventing
/// a scope, which would silently mix organizations.
pub fn configured_org_id(raw: Option<String>) -> Option<String> {
    raw.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The org id from a remote-settings cache document.
///
/// Kept as a pure parse so the file layout is tested without touching the
/// developer's real config home.
pub fn org_id_from_remote_settings_json(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    configured_org_id(
        value
            .get("settings")?
            .get("org_id")?
            .as_str()
            .map(str::to_string),
    )
}

/// Read the org id the orchestrator cached, when remote settings configured one.
pub fn cached_org_id() -> Option<String> {
    let path = codape_config::config_home().join("remote_settings_cache.json");
    let document = std::fs::read_to_string(path).ok()?;
    org_id_from_remote_settings_json(&document)
}

/// Build the org-scoped store, when an organization is configured.
pub fn org_memory_service(
    memory_base: &std::path::Path,
    org_id: Option<String>,
) -> Option<Arc<TeamMemorySyncService>> {
    let org_id = org_id?;
    Some(Arc::new(TeamMemorySyncService::new_with_org(
        "default".to_string(),
        memory_base.join("org"),
        org_id,
    )))
}

/// How many hook entries a settings document declares.
///
/// The loader accepts both a bare array and `{"hooks":[...]}`. This counts
/// top-level entries for the status display; it deliberately does not try to
/// validate them.
pub fn count_configured_hooks(value: &serde_json::Value) -> usize {
    value
        .get("hooks")
        .and_then(serde_json::Value::as_array)
        .or_else(|| value.as_array())
        .map_or(0, Vec::len)
}

/// Most loaded mods whose short hash is inlined in the startup line.
///
/// Above this count the line reports only the total: one line is the point,
/// and a directory of many mods would turn it into a wall of hashes. The full
/// list is always available from `ModRuntime::load_report`.
pub const MOD_HASHES_INLINE_LIMIT: usize = 3;

/// The one startup line that reports the mod load.
///
/// It names the count and directory, and says plainly that the SHA-256 values
/// are informational: Codape has no signature or trust store, so a hash is
/// not a verdict. For a small number of mods it also inlines a short hash per
/// loaded file; otherwise the count alone keeps the line short.
pub fn mods_startup_line(report: &[codape_mods::ModInfo], dir: &std::path::Path) -> String {
    use std::fmt::Write as _;

    let loaded: Vec<&codape_mods::ModInfo> = report.iter().filter(|info| info.loaded).collect();
    let skipped: Vec<&codape_mods::ModInfo> = report.iter().filter(|info| !info.loaded).collect();

    let mut line = if skipped.is_empty() {
        format!("mods: {} loaded from {}", loaded.len(), dir.display())
    } else {
        let names = skipped
            .iter()
            .map(|info| info.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "mods: {} of {} loaded from {} (skipped: {names})",
            loaded.len(),
            report.len(),
            dir.display()
        )
    };

    if !loaded.is_empty() && loaded.len() <= MOD_HASHES_INLINE_LIMIT {
        let hashes = loaded
            .iter()
            .map(|info| {
                let short = info.sha256.get(..12).unwrap_or(&info.sha256);
                format!("{}={short}", info.name)
            })
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(line, " [{hashes}]");
    }

    line.push_str(
        "; sha256 is informational only (no signature or trust store); \
         this code runs because you installed it",
    );
    line
}

/// Drop `type: "agent"` hook entries from a settings hooks document.
///
/// Returns the filtered document and how many entries were removed. Both shapes
/// [`codape_hooks`] accepts are handled — a bare hooks array and an object
/// with a `hooks` array — so the caller can gate the agent-kind path without
/// knowing which shape each source used. A document of any other shape is
/// returned unchanged and reported as zero skipped, so the hooks crate still
/// produces the structural error itself.
pub fn strip_agent_hooks(value: &serde_json::Value) -> (serde_json::Value, usize) {
    fn is_agent(entry: &serde_json::Value) -> bool {
        entry.get("type").and_then(serde_json::Value::as_str) == Some("agent")
    }
    fn keep(entries: &[serde_json::Value]) -> (Vec<serde_json::Value>, usize) {
        let kept: Vec<serde_json::Value> = entries
            .iter()
            .filter(|entry| !is_agent(entry))
            .cloned()
            .collect();
        let skipped = entries.len() - kept.len();
        (kept, skipped)
    }

    match value {
        serde_json::Value::Array(entries) => {
            let (kept, skipped) = keep(entries);
            (serde_json::Value::Array(kept), skipped)
        }
        serde_json::Value::Object(map) => {
            let Some(serde_json::Value::Array(entries)) = map.get("hooks") else {
                return (value.clone(), 0);
            };
            let (kept, skipped) = keep(entries);
            let mut filtered = map.clone();
            filtered.insert("hooks".into(), serde_json::Value::Array(kept));
            (serde_json::Value::Object(filtered), skipped)
        }
        _ => (value.clone(), 0),
    }
}

/// The result of `/macro`: either text to show, or commands to execute.
#[derive(Debug)]
pub enum MacroCommandOutcome {
    Message(String),
    Run(Vec<String>),
}

/// One `notify` change, normalized to the reference's three event kinds.
#[derive(Debug, Clone)]
pub struct FileChangeBatch {
    /// Every path the underlying event named (a rename names two).
    pub paths: Vec<String>,
    /// `"change"`, `"add"`, or `"unlink"` — the `event` value a hook sees.
    pub kind: &'static str,
}

/// A file watcher whose path set can grow after it is constructed.
///
/// The settings files are supplied at construction. A `SessionStart` hook can
/// return `watchPaths`, and a `FileChanged` hook may carry a static `watch`
/// list; both are added with [`add_paths`](Self::add_paths) once known. Unlike
/// The watcher keeps the kind of each change (`add`/`change`/`unlink`) so the
/// hook input can name it, which a path-only notification cannot.
#[cfg(feature = "hot-reload")]
#[derive(Debug)]
pub struct HookFileWatcher {
    pub watcher: notify::RecommendedWatcher,
    /// Paths already handed to `notify`, so a repeated sync is a no-op.
    pub watched: std::collections::HashSet<std::path::PathBuf>,
}

#[cfg(feature = "hot-reload")]
impl HookFileWatcher {
    /// Watch `paths` and return the event receiver.
    ///
    /// A path that does not exist yet is skipped, matching the old settings
    /// watcher: `notify` cannot watch a file it cannot see. A later
    /// [`add_paths`](Self::add_paths) call retries it.
    pub fn new(
        paths: &[std::path::PathBuf],
    ) -> Result<(Self, mpsc::UnboundedReceiver<FileChangeBatch>), notify::Error> {
        use notify::EventKind;

        let (tx, rx) = mpsc::unbounded_channel();
        let watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            let Ok(event) = result else {
                return;
            };
            let kind = match event.kind {
                EventKind::Create(_) => "add",
                EventKind::Remove(_) => "unlink",
                EventKind::Modify(_) => "change",
                // Access events are reads, not changes, and the rest carry no
                // meaning the hook contract can express.
                _ => return,
            };
            if event.paths.is_empty() {
                return;
            }
            let paths = event
                .paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            let _ = tx.send(FileChangeBatch { paths, kind });
        })?;

        let mut watcher = Self {
            watcher,
            watched: std::collections::HashSet::new(),
        };
        watcher.add_paths(paths.iter().cloned());
        Ok((watcher, rx))
    }

    /// Start watching any path not already watched.
    ///
    /// Relative paths are refused here as well: the engine validates them at
    /// parse time, but a programmatic caller must not be able to slip one in.
    pub fn add_paths<I>(&mut self, paths: I)
    where
        I: IntoIterator<Item = std::path::PathBuf>,
    {
        use notify::{RecursiveMode, Watcher};

        for path in paths {
            if !path.is_absolute() {
                tracing::warn!(path = %path.display(), "refusing to watch a relative path");
                continue;
            }
            if !self.watched.insert(path.clone()) {
                continue;
            }
            if !path.exists() {
                self.watched.remove(&path);
                continue;
            }
            if let Err(error) = self.watcher.watch(&path, RecursiveMode::NonRecursive) {
                self.watched.remove(&path);
                tracing::warn!(path = %path.display(), %error, "could not watch path");
            }
        }
    }
}

/// The settings files watched by default, when they exist.
#[cfg(feature = "hot-reload")]
pub fn default_settings_paths(cwd: &str) -> Vec<std::path::PathBuf> {
    [
        codape_config::config_home().join("settings.json"),
        std::path::Path::new(cwd).join(".codape/settings.json"),
    ]
    .into_iter()
    .filter(|path| path.exists())
    .collect()
}

/// Build the JSON input a `FileChanged` hook reads.
///
/// The reference shape is `{"file_path": "...", "event": "change|add|unlink"}`.
/// Each batch path gets its own event.
#[cfg(any(feature = "hot-reload", test))]
pub fn file_changed_input(path: &str, kind: &str) -> String {
    serde_json::json!({
        "file_path": path,
        "event": kind,
    })
    .to_string()
}

/// Fire `FileChanged` for every path in a batch through `hooks`.
///
/// The per-event input names one file and its kind; the `paths` context entry
/// keeps the whole batch so a hook can see a rename as one change rather than
/// two unrelated ones.
#[cfg(feature = "hot-reload")]
pub async fn fire_file_changed_batch(
    hooks: &dyn codape_core::hook_executor::HookExecutor,
    session_id: &str,
    batch: &FileChangeBatch,
) {
    let paths = batch.paths.join("\n");
    for path in &batch.paths {
        let mut context = HashMap::new();
        context.insert("paths".to_string(), paths.clone());
        context.insert("session_id".to_string(), session_id.to_string());
        context.insert("source".to_string(), "file_watcher".to_string());
        let result = hooks
            .fire_hook(
                codape_hooks::HookEvent::FileChanged.as_str(),
                &file_changed_input(path, batch.kind),
                &context,
            )
            .await;
        if !result.errors.is_empty() {
            tracing::warn!(errors = ?result.errors, "FileChanged hook errors");
        }
    }
}

/// Grace period granted to a teardown join before the joiner gives up on it.
///
/// A headless process that has already written its `result` frame owes the
/// harness a *bounded* exit, not a perfect one. Joining a notification or
/// monitor task is courtesy: the retro-console-soc trial of 2026-12-12 showed
/// an unbounded join outliving its own deadline by hours — a `notify` backend
/// thread keeping a channel (and therefore the join) alive long after the
/// watcher was dropped — while the finished run burned container wall clock
/// with nothing left to do.
pub const TEARDOWN_JOIN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Wait up to [`TEARDOWN_JOIN_GRACE`] for a teardown task, then take it over.
///
/// Returns whether the task ended within its grace. `abort()` is called on
/// expiry for the tasks it can still reach; for the shapes it cannot (a
/// blocking task ignores cancellation entirely) the bounded wait is what
/// actually protects the caller, which is the whole point of joining with a
/// grace instead of joining.
pub async fn join_with_grace(tag: &str, task: &mut tokio::task::JoinHandle<()>) -> bool {
    // `&mut *`: reborrow, so the handle survives an expired timeout and can
    // still be aborted below (owning it would let `timeout` consume it).
    match tokio::time::timeout(TEARDOWN_JOIN_GRACE, &mut *task).await {
        Ok(_) => true,
        Err(_elapsed) => {
            tracing::warn!(task = %tag, "teardown task outlived its grace; leaving it to runtime shutdown");
            task.abort();
            false
        }
    }
}

/// Keeps a headless run's watcher and firing task alive, then joins both.
#[cfg(feature = "hot-reload")]
#[derive(Debug)]
pub struct HeadlessHookWatcher {
    /// Dropping the watcher closes the channel, which ends the task — when
    /// the notify backend honors the drop. [`stop`](Self::stop) does not
    /// bet the run's deadline on that; see `TEARDOWN_JOIN_GRACE`.
    pub watcher: Option<HookFileWatcher>,
    pub task: tokio::task::JoinHandle<()>,
}

#[cfg(feature = "hot-reload")]
impl HeadlessHookWatcher {
    /// Stop watching, then wait for the firing task *within a grace*.
    pub async fn stop(mut self) {
        self.watcher.take();
        join_with_grace("file-changed-hook", &mut self.task).await;
    }
}

/// Whether an interactive TUI currently owns the terminal.
///
/// The process-wide SIGTERM handler exits the daemon/headless modes directly;
/// while the TUI is active it must step aside, because only the TUI can restore
/// the alternate screen and raw mode before exiting.
pub static TUI_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a headless turn is running and owns the closing `result` frame.
///
/// The process-wide SIGTERM handler exits the process immediately, which is
/// right for a daemon and wrong for a `--print` turn: exiting there skips the
/// turn's one closing frame, so the stream stops mid-turn and a supervisor
/// reading it cannot tell a timeout from a crash. While this is set the turn
/// loop handles the signal itself — it writes `subtype: "interrupted"`, then
/// exits — and the global handler steps aside.
pub static HEADLESS_TURN_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Marks a headless turn as owning the closing frame until this is dropped.
pub struct HeadlessTurnGuard;

impl HeadlessTurnGuard {
    pub fn enter() -> Self {
        HEADLESS_TURN_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for HeadlessTurnGuard {
    fn drop(&mut self) {
        HEADLESS_TURN_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Marks the TUI as owning the terminal until this value is dropped.
pub struct TuiActiveGuard;

impl TuiActiveGuard {
    pub fn enter() -> Self {
        TUI_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for TuiActiveGuard {
    fn drop(&mut self) {
        TUI_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// What the interactive loop asks the transcript writer to do.
pub enum SnapshotJob {
    /// Append these messages. The caller has already checked that the file
    /// holds exactly the history that precedes them.
    Append { messages: Vec<Message> },
    /// Write the file from scratch, for when the history shrank (compaction,
    /// rewind) or moved to a different session. Appending then would leave a
    /// tail the session no longer has.
    Rewrite { messages: Vec<Message> },
}

/// Carry out one job against a store. Shared by the writer thread and the
/// fallback that runs on the caller's thread.
pub fn apply_snapshot_job(
    store: &codape_memory::transcript::TranscriptStore,
    session_id: &str,
    job: &SnapshotJob,
) -> Result<(), codape_memory::transcript::TranscriptError> {
    match job {
        SnapshotJob::Append { messages } => messages
            .iter()
            .try_for_each(|message| store.append(session_id, message)),
        SnapshotJob::Rewrite { messages } => store.rewrite(session_id, messages),
    }
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// The thread that owns the interactive transcript's file.
///
/// `persist_interactive_snapshot` used to rewrite the whole transcript on the
/// UI thread at every tool step and once a second while text streams: O(n²) in
/// session length, plus a `sync_all` per write, inside the `async` draw loop.
/// The UI now hands over only the messages the file does not have yet and
/// moves on; this thread does the disk work.
pub struct SnapshotWriter {
    pub jobs: std::sync::mpsc::Sender<(String, SnapshotJob)>,
    pub thread: Option<std::thread::JoinHandle<()>>,
    /// Set by the writer thread when a job fails on disk. The sink reads it
    /// before its next job: an append that failed left the file missing the
    /// messages it claimed to have written, so the next job must be a
    /// rewrite or the gap stays on disk forever, silently.
    pub failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SnapshotWriter {
    /// `None` when the thread could not be spawned — the caller then writes
    /// inline. A lost transcript is bad; taking the session down over a
    /// thread-spawn failure is worse.
    pub fn start(dir: std::path::PathBuf) -> Option<Self> {
        let store = codape_memory::transcript::TranscriptStore::new(dir);
        let (jobs, inbox) = std::sync::mpsc::channel::<(String, SnapshotJob)>();
        let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = std::thread::Builder::new()
            .name("codape-transcript".into())
            .spawn({
                let failed = std::sync::Arc::clone(&failed);
                move || {
                    for (session_id, job) in inbox {
                        if let Err(error) = apply_snapshot_job(&store, &session_id, &job) {
                            tracing::warn!(
                                "failed to persist transcript for {session_id}: {error}"
                            );
                            failed.store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                }
            });
        match handle {
            Ok(thread) => Some(Self {
                jobs,
                thread: Some(thread),
                failed,
            }),
            Err(error) => {
                tracing::warn!("could not start the transcript writer, writing inline: {error}");
                None
            }
        }
    }

    /// Whether any queued job failed since the flag was last cleared.
    pub fn take_failure(&self) -> bool {
        self.failed.swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    pub fn send(&self, session_id: &str, job: SnapshotJob) {
        // A closed channel means the thread panicked. Say so; the session
        // carries on with a stale transcript rather than stopping.
        if self.jobs.send((session_id.to_string(), job)).is_err() {
            tracing::warn!("transcript writer is gone; this session's transcript is stale");
        }
    }
}

impl Drop for SnapshotWriter {
    fn drop(&mut self) {
        // Dropping the sender ends the `for job in inbox` loop, so the thread
        // finishes the queue and exits. Joining it means the last turn is on
        // disk before the process returns.
        let Some(thread) = self.thread.take() else {
            return;
        };
        let (placeholder, _dead) = std::sync::mpsc::channel::<(String, SnapshotJob)>();
        drop(std::mem::replace(&mut self.jobs, placeholder));
        let _ = thread.join();
    }
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// The writer plus what the file is known to hold.
pub struct TranscriptSink {
    /// The transcript directory the store points at. A cwd change makes this
    /// stale, and a sink writing into the old directory would be wrong.
    pub dir: std::path::PathBuf,
    pub session_id: String,
    /// How many messages have been handed over, in order. Compared against
    /// the history length to pick append or rewrite.
    pub written: usize,
    pub store: codape_memory::transcript::TranscriptStore,
    pub writer: Writer,
    /// An inline write failed: the next persist must rewrite. (The threaded
    /// writer reports through its own shared flag.)
    pub inline_failed: bool,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Where the jobs go. Decided once, on the first write.
pub enum Writer {
    /// Not yet started; the first job starts the thread or falls back.
    Unstarted,
    Thread(SnapshotWriter),
    /// The thread could not be spawned, so the caller's thread writes.
    Inline,
}

impl TranscriptSink {
    pub fn write(&mut self, job: SnapshotJob) {
        if matches!(self.writer, Writer::Unstarted) {
            self.writer =
                SnapshotWriter::start(self.dir.clone()).map_or(Writer::Inline, Writer::Thread);
        }
        match &self.writer {
            Writer::Thread(writer) => writer.send(&self.session_id, job),
            Writer::Inline | Writer::Unstarted => {
                if let Err(error) = apply_snapshot_job(&self.store, &self.session_id, &job) {
                    tracing::warn!(
                        "failed to persist transcript for {}: {error}",
                        self.session_id
                    );
                    self.inline_failed = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The retro-console-soc shape: a teardown task that ignores `abort()`
    /// (blocking work cannot be cancelled) must still not hold the joiner.
    #[tokio::test]
    async fn join_with_grace_frees_the_joiner_of_a_stubborn_task() {
        let mut task =
            tokio::task::spawn_blocking(|| std::thread::sleep(std::time::Duration::from_secs(3)));
        let started = std::time::Instant::now();
        let ended = join_with_grace("stubborn", &mut task).await;
        assert!(
            !ended,
            "a blocking task outlives the grace, by construction"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the grace bounds the wait, not the task"
        );
    }

    #[tokio::test]
    async fn join_with_grace_reports_a_task_that_ends_in_time() {
        let mut task = tokio::spawn(async {});
        assert!(join_with_grace("quick", &mut task).await);
    }

    /// `stop()` used to await the firing task unconditionally: a `notify`
    /// backend thread that outlives the watcher's drop kept the channel — and
    /// the join — alive long after the run had written its `result`.
    #[cfg(feature = "hot-reload")]
    #[tokio::test]
    async fn watcher_stop_does_not_wait_on_a_stranded_notifier_task() {
        let task =
            tokio::task::spawn_blocking(|| std::thread::sleep(std::time::Duration::from_secs(3)));
        let watcher = HeadlessHookWatcher {
            watcher: None,
            task,
        };
        let started = std::time::Instant::now();
        watcher.stop().await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "stop() is bounded even when the task ignores cancellation"
        );
    }
}
