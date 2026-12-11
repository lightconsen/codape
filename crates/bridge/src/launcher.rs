//! Production entry point for the bridge worker.
//!
//! `codape bridge` resolves a [`BridgeLaunchConfig`] from CLI flags and
//! environment variables, builds the configured transport through
//! `codape_bridge::transport::default_factory()`, constructs a [`Bridge`],
//! and runs [`Bridge::serve_transport`] until Ctrl+C or SIGTERM.
//!
//! The transport is injectable ([`run_with_transport`]) so tests can drive a
//! real bridge over an in-process transport without a network.

use crate::archive::{ProcessRegistry, UsageStats};
use crate::heartbeat::HeartbeatConfig;
use crate::orchestrator::{Bridge, BridgeConfig, BridgeEvent, BridgeStopHandle};
use crate::poller::{
    ClaimOutcome, ControlPlaneClient, DEFAULT_CLAIM_PATH_TEMPLATE, HttpControlPlaneClient,
};
use crate::transport::{Transport, TransportConfig, default_factory};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::process::Command;

mod child;
mod sessions;

// The test module still reaches these through `use super::*`.
#[cfg(test)]
use crate::permission::PermissionResponse;
#[cfg(all(test, unix))]
use child::signal;
use child::{run_child_streaming, shutdown_grace, spawn_registered_child};
#[cfg(test)]
use child::{shutdown_grace_from, terminate_child, usage_from_result};
use sessions::{PermissionTracker, RunningSession, SessionCompletion, SpawnedSession};

/// What `codape bridge` resolved from its command line and environment.
///
/// The clap struct lives in the CLI, which owns the flags; this is the plain
/// shape the worker takes, so the worker does not depend on a parser. The
/// field names match its CLI counterpart one for one.
#[derive(Debug, Clone)]
pub struct BridgeLaunchArgs {
    /// Control-plane base URL (HTTP API).
    pub control_plane_url: Option<String>,
    /// Environment identifier registered with the control plane.
    pub env_id: Option<String>,
    /// Git repository root.
    pub repo_root: Option<std::path::PathBuf>,
    /// Base directory for session worktrees.
    pub worktree_base: Option<std::path::PathBuf>,
    /// Base directory for session data.
    pub session_base: Option<std::path::PathBuf>,
    /// Base directory for archived sessions.
    pub archive_base: Option<std::path::PathBuf>,
    /// How many sessions this worker runs at once.
    pub max_concurrent: usize,
    /// Transport kind: `websocket` or a polling control plane.
    pub transport: String,
    /// Transport endpoint, when the kind needs one.
    pub transport_url: Option<String>,
    /// Connection identifier the control plane issued.
    pub connection_id: Option<String>,
    /// Bearer token for the control plane.
    pub auth_token: Option<String>,
    /// Heartbeat interval, in seconds.
    pub heartbeat_interval_secs: u64,
    /// Heartbeat timeout, in seconds.
    pub heartbeat_timeout_secs: u64,
    /// Heartbeats missed before the connection reads as degraded.
    pub heartbeat_degraded_threshold: usize,
    /// Heartbeats missed before the connection reads as lost.
    pub heartbeat_lost_threshold: usize,
    /// How often to poll, in seconds.
    pub poll_interval_secs: u64,
    /// Control-plane path to claim work from.
    pub claim_path: Option<String>,
}

/// Environment variable naming the control-plane HTTP API.
pub const ENV_CONTROL_PLANE_URL: &str = "CODAPE_BRIDGE_CONTROL_PLANE_URL";
/// Environment variable naming this environment.
pub const ENV_ENV_ID: &str = "CODAPE_BRIDGE_ENV_ID";
/// Environment variable naming the repository root.
pub const ENV_REPO_ROOT: &str = "CODAPE_BRIDGE_REPO_ROOT";
/// Environment variable naming the worktree base directory.
pub const ENV_WORKTREE_BASE: &str = "CODAPE_BRIDGE_WORKTREE_BASE";
/// Environment variable naming the session base directory.
pub const ENV_SESSION_BASE: &str = "CODAPE_BRIDGE_SESSION_BASE";
/// Environment variable naming the archive base directory.
pub const ENV_ARCHIVE_BASE: &str = "CODAPE_BRIDGE_ARCHIVE_BASE";
/// Environment variable selecting the transport kind.
pub const ENV_TRANSPORT: &str = "CODAPE_BRIDGE_TRANSPORT";
/// Environment variable naming the transport endpoint. The historical spelling
/// is a `ws://host:port` URL.
pub const ENV_TRANSPORT_URL: &str = "CODAPE_BRIDGE_URL";
/// Environment variable overriding the transport connection ID.
pub const ENV_CONNECTION_ID: &str = "CODAPE_BRIDGE_CONNECTION_ID";
/// Environment variable carrying the bearer token. Prefer a flag or an
/// inherited environment over a shell history entry.
pub const ENV_AUTH_TOKEN: &str = "CODAPE_BRIDGE_TOKEN";
/// Environment variable setting the assignment poll interval, in seconds.
pub const ENV_POLL_INTERVAL_SECS: &str = "CODAPE_BRIDGE_POLL_INTERVAL_SECS";
/// Environment variable overriding the assignment claim path template.
pub const ENV_CLAIM_PATH: &str = "CODAPE_BRIDGE_CLAIM_PATH";
/// Environment variable bounding how long a child's permission request may
/// wait for an answer, in seconds. `0` disables the bound.
pub const ENV_APPROVAL_TIMEOUT_SECS: &str = "CODAPE_BRIDGE_APPROVAL_TIMEOUT_SECS";

/// Default transport kind: the real gateway transport.
pub const DEFAULT_TRANSPORT: &str = "websocket";
/// Default maximum concurrent sessions.
pub const DEFAULT_MAX_CONCURRENT: usize = 5;
/// Default interval between control-plane assignment polls.
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;
/// Default bound on a child's permission request, in seconds.
///
/// Five minutes is long enough for a person to notice and answer an approval
/// on a remote session, and short enough that a gateway that dropped the
/// question does not leave the child blocked forever.
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 300;
/// How many times registration is attempted before the worker exits.
pub const REGISTRATION_ATTEMPTS: usize = 5;

/// How long a session child gets to exit after a graceful termination request
/// before the worker kills it.
pub const SESSION_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// How long the worker waits for its session tasks to finish after cancelling
/// them before aborting the remaining tasks.
pub const SESSION_TASK_SHUTDOWN_GRACE: Duration = Duration::from_secs(6);

/// A cancellation signal handed to a running session.
///
/// Each session task owns one; the worker cancels it on shutdown. The default
/// runner turns that into `SIGTERM` (Unix) or process termination (Windows),
/// then waits for the child to exit before killing it.
#[derive(Debug, Clone)]
pub struct SessionStop {
    cancelled: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl SessionStop {
    /// Create a session stop signal that has not been cancelled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Ask the session to stop.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        // As with `BridgeStopHandle`, a permit left behind means a cancel
        // requested before the runner starts waiting is not lost.
        self.notify.notify_one();
    }

    /// Whether a stop has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Wait until a stop is requested.
    pub async fn wait(&self) {
        while !self.is_cancelled() {
            self.notify.notified().await;
        }
    }
}

impl Default for SessionStop {
    fn default() -> Self {
        Self::new()
    }
}

/// One line of a session's stdout or stderr, bound for the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOutputLine {
    /// Session the line came from.
    pub session_id: String,
    /// `"stdout"` or `"stderr"`.
    pub stream: &'static str,
    /// The line, without its trailing newline.
    pub line: String,
}

/// One tool-approval request emitted by a session's child process.
///
/// This is the launcher's view of a `control_request`/`can_use_tool` frame:
/// the child has stopped and will not continue until it receives an answer on
/// stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildPermissionRequest {
    /// Session whose child asked.
    pub session_id: String,
    /// The id the child chose; the answer must echo it.
    pub request_id: String,
    /// Tool that wants to run.
    pub tool_name: String,
    /// The tool's input, unmodified.
    pub input: Value,
    /// Why the tool needs approval.
    pub reason: String,
    /// Whether the child offered a session-wide answer.
    pub allow_session: bool,
}

/// The launcher's answer to a [`ChildPermissionRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildPermissionDecision {
    /// Request being answered.
    pub request_id: String,
    /// Whether the tool may run.
    pub allow: bool,
    /// Whether the approval covers the rest of the session.
    pub allow_session: bool,
    /// Detail written into the `control_response`.
    pub message: String,
}

/// The receiving half of a session's decision channel.
///
/// Stored in a slot because [`SessionRunner::run`] receives a shared reference
/// to the context; the process runner takes the receiver once, at the start of
/// the run.
pub type PermissionDecisionSlot =
    Arc<std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<ChildPermissionDecision>>>>;

/// Everything a [`SessionRunner`] needs for one session.
#[derive(Debug, Clone)]
pub struct SessionContext<'a> {
    /// Session ID assigned by the control plane.
    pub session_id: &'a str,
    /// Prompt to run.
    pub prompt: &'a str,
    /// Directory the child runs in.
    pub work_dir: &'a Path,
    /// Directory where the runner writes the transcript and stderr log.
    pub session_dir: &'a Path,
    /// Where the runner sends each output line as the child produces it.
    ///
    /// `None` when the caller does not want streaming (a test, or a runner
    /// used outside the worker loop).
    pub output: Option<tokio::sync::mpsc::UnboundedSender<SessionOutputLine>>,
    /// Where the runner sends each `can_use_tool` request the child emits.
    ///
    /// `None` when nobody is listening; the child then keeps waiting, which is
    /// the pre-existing behaviour for a runner used outside the worker loop.
    pub permission_requests: Option<tokio::sync::mpsc::UnboundedSender<ChildPermissionRequest>>,
    /// Answers the launcher routed to this session.
    pub permission_decisions: Option<PermissionDecisionSlot>,
    /// The bridge's registry of live session processes.
    ///
    /// The runner registers the child it spawns here, so the bridge's cleanup
    /// terminates the process tree it owns rather than an empty map. `None`
    /// when the runner is driven outside the worker loop (a test, or a
    /// standalone runner), where there is no cleanup to register for.
    pub process_registry: Option<ProcessRegistry>,
}

/// What a successful session produced.
#[derive(Debug, Clone, Default)]
pub struct SessionOutput {
    /// Complete child stdout transcript, one JSON frame per line.
    pub transcript: String,
    /// Usage reported by the turn's final `result` frame.
    pub usage: UsageStats,
}

/// Runs a spawned assignment's prompt in its working directory.
///
/// The default implementation starts this executable headless. Tests inject a
/// fake so a worker can be exercised without running an agent turn.
#[async_trait::async_trait]
pub trait SessionRunner: Send + Sync {
    /// Run one session.
    ///
    /// Returns the captured transcript and usage when the session finished
    /// successfully, or a short error (including the exit status when one is
    /// available) otherwise. `stop` is cancelled when the bridge shuts down;
    /// a runner should terminate its child gracefully in response.
    async fn run(
        &self,
        context: &SessionContext<'_>,
        stop: SessionStop,
    ) -> Result<SessionOutput, String>;
}

/// Runs a session by invoking this executable in headless, streaming mode.
#[derive(Debug, Clone)]
pub struct ProcessSessionRunner {
    /// Grace period between the termination request and the kill.
    grace: Duration,
}

impl Default for ProcessSessionRunner {
    fn default() -> Self {
        Self {
            grace: shutdown_grace(),
        }
    }
}

impl ProcessSessionRunner {
    /// Create a runner with the default shutdown grace period.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a runner with an explicit shutdown grace period.
    #[must_use]
    pub const fn with_grace(grace: Duration) -> Self {
        Self { grace }
    }
}

/// Build the headless invocation for a session.
///
/// `--output-format stream-json` makes the child write one JSON object per
/// line, ending each turn with a single `result` frame. The prompt is passed
/// as one positional argument after `--`, so it reaches the child verbatim and
/// no shell ever sees it.
/// The child command a session runs, as argv.
///
/// Public because the CLI's tests assert that the argv this builds is one
/// the CLI's own parser accepts — the two halves of that contract live on
/// opposite sides of this crate boundary.
pub fn session_command(prompt: &str, work_dir: &Path) -> Result<Command, String> {
    let executable = std::env::current_exe()
        .map_err(|err| format!("cannot locate the codape executable: {err}"))?;
    let mut command = Command::new(executable);
    command
        .arg("--print")
        .arg("--output-format")
        .arg("stream-json")
        .arg("--")
        .arg(prompt)
        .current_dir(work_dir)
        // The child's `control_response` answers arrive here. The prompt is
        // still positional, so stdin carries the control channel only.
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Dropping the future (shutdown, panic) kills the child instead of
        // leaving an orphan agent turn behind. Normal shutdown asks NICELY
        // first; see `terminate_child`.
        .kill_on_drop(true);
    Ok(command)
}

#[async_trait::async_trait]
impl SessionRunner for ProcessSessionRunner {
    async fn run(
        &self,
        context: &SessionContext<'_>,
        stop: SessionStop,
    ) -> Result<SessionOutput, String> {
        let mut command = session_command(context.prompt, context.work_dir)?;
        // Spawn inside a process tree and register it with the bridge, so the
        // cleanup that runs when the session ends terminates the child (and
        // anything it started) instead of an empty map.
        let (child, tree) = spawn_registered_child(
            &mut command,
            context.session_id,
            context.process_registry.as_ref(),
        )?;
        // A shared reference cannot move the receiver out, so the launcher
        // leaves it in the slot and the one runner that owns the child takes
        // it here.
        let decisions = context
            .permission_decisions
            .as_ref()
            .and_then(|slot| slot.lock().ok().and_then(|mut slot| slot.take()));
        run_child_streaming(
            child,
            context.session_id,
            context.session_dir,
            context.output.clone(),
            context.permission_requests.clone(),
            decisions,
            stop,
            self.grace,
            // Only a child that went through `ProcessTree::prepare` leads its
            // own group, and that only happens when a registry was supplied.
            // Without one the child stays in *our* group, so `kill -TERM -pid`
            // would name a group that either does not exist or belongs to
            // somebody else. Ask the spawn result instead of assuming.
            tree.is_some(),
        )
        .await
    }
}

/// Errors raised while turning CLI arguments into a launch configuration.
#[derive(Debug, thiserror::Error)]
pub enum BridgeConfigError {
    /// One or more required values were not supplied by flag or environment.
    #[error("missing required bridge configuration: {0}")]
    MissingRequired(String),
    /// A supplied value cannot be used as given.
    #[error("invalid bridge configuration: {0}")]
    Invalid(String),
}

/// A fully resolved bridge launch configuration.
#[derive(Debug, Clone)]
pub struct BridgeLaunchConfig {
    /// Control-plane base URL (HTTP API).
    pub control_plane_url: String,
    /// Environment identifier.
    pub env_id: String,
    /// Git repository root.
    pub repo_root: PathBuf,
    /// Base directory for worktrees.
    pub worktree_base: PathBuf,
    /// Base directory for session data.
    pub session_base: PathBuf,
    /// Base directory for archives.
    pub archive_base: PathBuf,
    /// Maximum concurrent sessions.
    pub max_concurrent: usize,
    /// Heartbeat settings.
    pub heartbeat: HeartbeatConfig,
    /// Registered transport kind.
    pub transport: String,
    /// Transport endpoint.
    pub transport_url: String,
    /// Connection identifier reported by the transport.
    pub connection_id: String,
    /// Optional bearer token.
    pub auth_token: Option<String>,
    /// How often to fetch assignments and report capacity.
    pub poll_interval: Duration,
    /// Path template used to claim an assignment before running it.
    pub claim_path: String,
    /// How long a child's permission request may wait for an answer.
    ///
    /// `None` means no bound: the request waits until it is answered or the
    /// child exits, which is the historical behaviour selected explicitly
    /// with `CODAPE_BRIDGE_APPROVAL_TIMEOUT_SECS=0`.
    pub approval_timeout: Option<Duration>,
}

impl BridgeLaunchConfig {
    /// Resolve flags, falling back to `env` for values the parser left empty.
    ///
    /// In production `env` is `std::env::var(..).ok()`; tests inject a map so
    /// the mapping can be checked without mutating the process environment.
    pub fn resolve<F>(
        args: &BridgeLaunchArgs,
        cwd: &Path,
        env: F,
    ) -> Result<Self, BridgeConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let control_plane_url = optional_string(
            args.control_plane_url.as_deref(),
            env(ENV_CONTROL_PLANE_URL),
        );
        let env_id = optional_string(args.env_id.as_deref(), env(ENV_ENV_ID));

        // Both required values are reported together; a person running the
        // command for the first time should not have to fix one at a time.
        if control_plane_url.is_none() || env_id.is_none() {
            let mut missing = Vec::new();
            if control_plane_url.is_none() {
                missing.push(format!("--control-plane-url (${ENV_CONTROL_PLANE_URL})"));
            }
            if env_id.is_none() {
                missing.push(format!("--env-id (${ENV_ENV_ID})"));
            }
            return Err(BridgeConfigError::MissingRequired(missing.join(", ")));
        }
        // The poller appends `/api/...`, so a trailing slash would produce a
        // doubled separator.
        let control_plane_url = control_plane_url
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string();
        let env_id = env_id.unwrap_or_default();

        let repo_root = optional_path(args.repo_root.clone(), env(ENV_REPO_ROOT))
            .unwrap_or_else(|| cwd.to_path_buf());
        if !repo_root.is_dir() {
            return Err(BridgeConfigError::Invalid(format!(
                "repository root {} is not a directory",
                repo_root.display()
            )));
        }

        let worktree_base = optional_path(args.worktree_base.clone(), env(ENV_WORKTREE_BASE))
            .unwrap_or_else(|| repo_root.join(".codape/worktrees"));
        let session_base = optional_path(args.session_base.clone(), env(ENV_SESSION_BASE))
            .unwrap_or_else(|| repo_root.join(".codape/sessions"));
        let archive_base = optional_path(args.archive_base.clone(), env(ENV_ARCHIVE_BASE))
            .unwrap_or_else(|| repo_root.join(".codape/archives"));

        if args.max_concurrent == 0 {
            return Err(BridgeConfigError::Invalid(
                "--max-concurrent must be at least 1".into(),
            ));
        }
        if args.heartbeat_interval_secs == 0 {
            return Err(BridgeConfigError::Invalid(
                "--heartbeat-interval-secs must be at least 1".into(),
            ));
        }
        if args.heartbeat_timeout_secs == 0 {
            return Err(BridgeConfigError::Invalid(
                "--heartbeat-timeout-secs must be at least 1".into(),
            ));
        }
        if args.heartbeat_degraded_threshold == 0 {
            return Err(BridgeConfigError::Invalid(
                "--heartbeat-degraded-threshold must be at least 1".into(),
            ));
        }
        if args.heartbeat_lost_threshold < args.heartbeat_degraded_threshold {
            return Err(BridgeConfigError::Invalid(format!(
                "--heartbeat-lost-threshold ({}) must be at least the degraded threshold ({})",
                args.heartbeat_lost_threshold, args.heartbeat_degraded_threshold
            )));
        }
        if args.poll_interval_secs == 0 {
            return Err(BridgeConfigError::Invalid(
                "--poll-interval-secs must be at least 1".into(),
            ));
        }

        let transport = optional_string(Some(args.transport.as_str()), env(ENV_TRANSPORT))
            .unwrap_or_else(|| DEFAULT_TRANSPORT.to_string());
        let transport_url = optional_string(args.transport_url.as_deref(), env(ENV_TRANSPORT_URL))
            .unwrap_or_else(|| derive_transport_url(&control_plane_url));
        let connection_id = optional_string(args.connection_id.as_deref(), env(ENV_CONNECTION_ID))
            .unwrap_or_else(|| env_id.clone());
        let auth_token = optional_string(args.auth_token.as_deref(), env(ENV_AUTH_TOKEN));
        let claim_path = optional_string(args.claim_path.as_deref(), env(ENV_CLAIM_PATH))
            .unwrap_or_else(|| DEFAULT_CLAIM_PATH_TEMPLATE.to_string());
        if !claim_path.contains("{assignment_id}") {
            return Err(BridgeConfigError::Invalid(format!(
                "--claim-path must contain {{assignment_id}}, got '{claim_path}'"
            )));
        }

        // A bound of zero is the explicit opt-out; any other value has to be
        // a whole number of seconds.
        let approval_timeout = match env(ENV_APPROVAL_TIMEOUT_SECS) {
            None => Some(Duration::from_secs(DEFAULT_APPROVAL_TIMEOUT_SECS)),
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(secs) => Some(Duration::from_secs(secs)),
                Err(_) => {
                    return Err(BridgeConfigError::Invalid(format!(
                        "${ENV_APPROVAL_TIMEOUT_SECS} must be a whole number of seconds \
                         (0 disables the bound), got '{raw}'"
                    )));
                }
            },
        };

        if is_websocket(&transport) && !is_websocket_url(&transport_url) {
            return Err(BridgeConfigError::Invalid(format!(
                "transport '{transport}' needs a ws:// or wss:// URL, got '{transport_url}' \
                 (set --transport-url or ${ENV_TRANSPORT_URL})"
            )));
        }

        Ok(Self {
            control_plane_url,
            env_id,
            repo_root,
            worktree_base,
            session_base,
            archive_base,
            max_concurrent: args.max_concurrent,
            heartbeat: HeartbeatConfig {
                interval_secs: args.heartbeat_interval_secs,
                timeout_secs: args.heartbeat_timeout_secs,
                degraded_threshold: args.heartbeat_degraded_threshold,
                lost_threshold: args.heartbeat_lost_threshold,
            },
            transport,
            transport_url,
            connection_id,
            auth_token,
            poll_interval: Duration::from_secs(args.poll_interval_secs),
            claim_path,
            approval_timeout,
        })
    }

    /// Build the orchestrator configuration.
    #[must_use]
    pub fn bridge_config(&self) -> BridgeConfig {
        BridgeConfig {
            env_id: self.env_id.clone(),
            max_concurrent: self.max_concurrent,
            control_plane_url: self.control_plane_url.clone(),
            repo_root: self.repo_root.clone(),
            worktree_base: self.worktree_base.clone(),
            session_base: self.session_base.clone(),
            archive_base: self.archive_base.clone(),
            heartbeat: self.heartbeat,
        }
    }

    /// Endpoint label for diagnostics, with credentials left out.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        if is_websocket(&self.transport) {
            &self.transport_url
        } else {
            &self.env_id
        }
    }
}

/// Build the production transport from the resolved configuration.
///
/// Returns an error for an unregistered transport kind; it never silently
/// substitutes a no-op transport.
pub fn create_transport(config: &BridgeLaunchConfig) -> Result<Box<dyn Transport>> {
    let factory = default_factory();
    // The HTTP-poll transport addresses the gateway's per-environment frame
    // mailbox, so it needs the environment id. `connection_id` is a free-form
    // label that `--connection-id` may override; using it here would silently
    // read another environment's mailbox.
    let connection_id = if is_polling_transport(&config.transport) {
        config.env_id.clone()
    } else {
        config.connection_id.clone()
    };
    let transport_config = TransportConfig {
        kind: config.transport.clone(),
        endpoint: config.endpoint().to_string(),
        connection_id,
        auth_token: config.auth_token.clone(),
    };

    factory.create_configured(&transport_config).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown bridge transport '{}'; available transports: {}",
            config.transport,
            factory.registered_types().join(", ")
        )
    })
}

/// Whether a transport kind reads the gateway's frame mailbox.
///
/// Those address an environment, not a connection label.
#[must_use]
fn is_polling_transport(kind: &str) -> bool {
    matches!(kind, "http-poll" | "http")
}

/// Resolve the configuration, build the transport, and serve until shutdown.
pub async fn run(args: BridgeLaunchArgs, cwd: &Path) -> Result<()> {
    let config = BridgeLaunchConfig::resolve(&args, cwd, |key| std::env::var(key).ok())
        .context("cannot start the bridge")?;
    let transport = create_transport(&config)?;

    tracing::info!(
        env_id = %config.env_id,
        transport = %config.transport,
        endpoint = %config.endpoint(),
        control_plane = %config.control_plane_url,
        max_concurrent = config.max_concurrent,
        "starting bridge worker"
    );

    BRIDGE_ACTIVE.store(true, Ordering::Release);
    run_with_transport(config, transport, shutdown_signal()).await
}

/// Run a bridge over an injected transport until `shutdown` resolves.
///
/// This is the seam used by tests: the transport is supplied by the caller
/// and no process-wide signal handler is installed. The control plane is the
/// HTTP client built from `config.control_plane_url`.
pub async fn run_with_transport<F>(
    config: BridgeLaunchConfig,
    transport: Box<dyn Transport>,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let mut control_plane = HttpControlPlaneClient::new(config.control_plane_url.clone())
        .with_claim_path(config.claim_path.clone());
    if let Some(ref token) = config.auth_token {
        control_plane = control_plane.with_auth(token.clone());
    }
    run_with_control_plane(
        config,
        transport,
        Arc::new(control_plane),
        Arc::new(ProcessSessionRunner::default()),
        shutdown,
    )
    .await
}

/// Run a bridge over injected transport, control-plane, and session runners.
///
/// The dependencies are supplied by the caller, so tests can exercise
/// registration, assignment spawning, session execution, capacity reporting,
/// and shutdown without a live server or a child process.
pub async fn run_with_control_plane<F>(
    config: BridgeLaunchConfig,
    transport: Box<dyn Transport>,
    control_plane: Arc<dyn ControlPlaneClient>,
    runner: Arc<dyn SessionRunner>,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let mut bridge = Bridge::with_control_plane(config.bridge_config(), transport, control_plane);

    bridge.connect().await.map_err(|err| {
        anyhow::anyhow!(
            "bridge transport '{}' could not connect to {}: {err}",
            config.transport,
            config.endpoint()
        )
    })?;

    let stop = bridge.stop_handle();
    let shutdown_stop = stop.clone();
    let shutdown_task = tokio::spawn(async move {
        shutdown.await;
        shutdown_stop.stop();
    });

    let result = run_worker(&mut bridge, &config, &stop, runner).await;

    let _ = bridge.disconnect().await;
    shutdown_task.abort();
    result
}

/// Register, then run the assignment and transport loops until shutdown.
async fn run_worker(
    bridge: &mut Bridge,
    config: &BridgeLaunchConfig,
    stop: &BridgeStopHandle,
    runner: Arc<dyn SessionRunner>,
) -> Result<()> {
    register_with_retry(bridge, stop)
        .await
        .context("cannot start the bridge worker")?;

    let initial_report = tokio::select! {
        result = bridge.report_capacity_to_server() => result,
        () = stop.wait() => return Ok(()),
    };
    if let Err(err) = initial_report {
        tracing::warn!("initial capacity report failed: {err}");
    }

    let mut ticker = tokio::time::interval(config.poll_interval);
    // The first tick completes immediately, so the first assignment fetch and
    // capacity report happen as soon as registration succeeds.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let (completion_tx, mut completion_rx) =
        tokio::sync::mpsc::unbounded_channel::<SessionCompletion>();
    // Lines a session's readers produce. The original sender stays alive for
    // the life of the worker so `recv` never reports "all senders dropped"
    // while sessions can still be spawned.
    let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel::<SessionOutputLine>();
    // Permission requests the children emit. The launcher owns the bridge
    // (and its transport), so the request has to travel back here before it
    // can become a `permission_request` frame.
    let (permission_request_tx, mut permission_request_rx) =
        tokio::sync::mpsc::unbounded_channel::<ChildPermissionRequest>();
    // Expired bounded waits report their request id here; the tracker decides
    // whether the answer or the deadline won.
    let (permission_timeout_tx, mut permission_timeout_rx) =
        tokio::sync::mpsc::unbounded_channel::<String>();
    let mut permissions = PermissionTracker::new(config.approval_timeout, permission_timeout_tx);
    // Subscribed once: `respond_to_permission` broadcasts the resolution, and
    // the serve loop may complete at any point in the select.
    let mut bridge_events = bridge.subscribe();
    let mut running: HashMap<String, RunningSession> = HashMap::new();
    let mut serve_error = None;

    loop {
        if stop.is_stopped() {
            break;
        }

        tokio::select! {
            served = bridge.serve_transport() => {
                // Exhausted reconnect attempts surface as an error here, and
                // the worker exits rather than silently sitting on a dead
                // transport.
                if let Err(err) = served {
                    serve_error = Some(err);
                } else {
                    tracing::info!("bridge transport serve loop ended");
                }
                break;
            }
            done = completion_rx.recv() => {
                if let Some(done) = done {
                    running.remove(&done.session_id);
                    permissions.forget_session(&done.session_id);
                    finish_session(bridge, done).await;
                    // `finish_session` queued the terminal state; the serve
                    // loop owns the transport, so flush while we have it.
                    flush_session_writes(bridge).await;
                }
            }
            line = output_rx.recv() => {
                if let Some(line) = line
                    && let Err(err) = bridge
                        .forward_session_output(&line.session_id, line.stream, &line.line)
                        .await
                    {
                        tracing::warn!(
                            session_id = %line.session_id,
                            error = %err,
                            "could not forward session output"
                        );
                    }
            }
            request = permission_request_rx.recv() => {
                if let Some(request) = request {
                    permissions.register(bridge, &running, request).await;
                }
            }
            request_id = permission_timeout_rx.recv() => {
                if let Some(request_id) = request_id {
                    permissions.expire(bridge, &request_id);
                }
            }
            event = bridge_events.recv() => {
                // Every event other than a resolution is informational here;
                // lagging is fine because the resolution is also visible in
                // the router (`get_permission_response`).
                if let Ok(BridgeEvent::PermissionResolved { request_id, .. }) = event {
                    permissions.deliver(bridge, &request_id);
                }
            }
            _ = ticker.tick() => {
                if stop.is_stopped() {
                    break;
                }
                let spawned = assignment_tick(bridge, stop, &config.session_base).await;
                if stop.is_stopped() {
                    for session in spawned {
                        bridge.fail_session(
                            &session.session_id,
                            "bridge shut down before the session started".into(),
                        );
                    }
                } else {
                    spawn_session_tasks(
                        spawned,
                        &runner,
                        &completion_tx,
                        &output_tx,
                        &permission_request_tx,
                        &bridge.process_registry(),
                        &mut running,
                    );
                }
                // Permission requests created by a bridge-side producer wait
                // here until this loop owns the transport again.
                if let Err(err) = bridge.send_pending_permission_requests().await {
                    tracing::warn!(error = %err, "could not send pending permission requests");
                }
                // State writes queued by a successful spawn wait for the
                // same moment: the loop owns the transport here.
                flush_session_writes(bridge).await;
            }
        }
    }

    stop_running_sessions(bridge, &mut running).await;
    tracing::info!("bridge worker stopped");

    serve_error.map_or_else(
        || Ok(()),
        |err| Err(anyhow::anyhow!("bridge serve loop failed: {err}")),
    )
}

/// Start one task per spawned session and remember it for shutdown.
fn spawn_session_tasks(
    sessions: Vec<SpawnedSession>,
    runner: &Arc<dyn SessionRunner>,
    completion_tx: &tokio::sync::mpsc::UnboundedSender<SessionCompletion>,
    output_tx: &tokio::sync::mpsc::UnboundedSender<SessionOutputLine>,
    permission_request_tx: &tokio::sync::mpsc::UnboundedSender<ChildPermissionRequest>,
    process_registry: &ProcessRegistry,
    running: &mut HashMap<String, RunningSession>,
) {
    for session in sessions {
        let session_id = session.session_id.clone();
        let completion_tx = completion_tx.clone();
        let output_tx = output_tx.clone();
        let permission_request_tx = permission_request_tx.clone();
        let runner = Arc::clone(runner);
        // The bridge's own registry, so the runner's child is visible to the
        // cleanup that runs when the session ends.
        let process_registry = process_registry.clone();
        let stop = SessionStop::new();
        let task_stop = stop.clone();
        // One decision channel per child. The task owns the receiving end
        // (through the slot) and the running-session entry keeps the sending
        // end alive; per-request clones go into the launcher's pending map.
        let (permission_tx, permission_rx) =
            tokio::sync::mpsc::unbounded_channel::<ChildPermissionDecision>();
        let decision_slot: PermissionDecisionSlot =
            Arc::new(std::sync::Mutex::new(Some(permission_rx)));
        let handle = tokio::spawn(async move {
            let context = SessionContext {
                session_id: &session.session_id,
                prompt: &session.prompt,
                work_dir: &session.work_dir,
                session_dir: &session.session_dir,
                output: Some(output_tx),
                permission_requests: Some(permission_request_tx),
                permission_decisions: Some(decision_slot),
                process_registry: Some(process_registry),
            };
            let outcome = runner.run(&context, task_stop).await;
            let _ = completion_tx.send(SessionCompletion {
                session_id: session.session_id,
                outcome,
            });
        });
        running.insert(
            session_id,
            RunningSession {
                handle,
                stop,
                permission_tx,
            },
        );
    }
}

/// Queue a fenced state write for the control plane.
///
/// A worker registered without an epoch (the control plane did not report
/// one) cannot produce a write the gateway can order; that is a deployment
/// limitation, not a reason to stop the session, so it is warned about once
/// and otherwise ignored.
fn queue_session_state(bridge: &mut Bridge, session_id: &str, state: &str) {
    if let Err(error) = bridge.queue_session_write(session_id, state) {
        static WARNED_NO_EPOCH: AtomicBool = AtomicBool::new(false);
        if !WARNED_NO_EPOCH.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                error = %error,
                "not sending session state writes: registration assigned no worker epoch"
            );
        }
    }
}

/// Flush queued state writes over the transport.
async fn flush_session_writes(bridge: &mut Bridge) {
    if let Err(err) = bridge.send_pending_session_writes().await {
        tracing::warn!(error = %err, "could not send pending session writes");
    }
}

/// Apply a finished session's outcome and free its capacity slot.
async fn finish_session(bridge: &mut Bridge, done: SessionCompletion) {
    let final_state = match done.outcome {
        Ok(output) => {
            if let Err(err) = bridge
                .complete_session(&done.session_id, &output.transcript, output.usage)
                .await
            {
                tracing::warn!(
                    session_id = %done.session_id,
                    error = %err,
                    "failed to complete bridge session"
                );
                // `complete_session` frees the slot only after it succeeds.
                bridge.fail_session(&done.session_id, err);
                "failed"
            } else {
                tracing::info!(session_id = %done.session_id, "bridge session completed");
                "completed"
            }
        }
        Err(err) => {
            tracing::warn!(
                session_id = %done.session_id,
                error = %err,
                "bridge session failed"
            );
            bridge.fail_session(&done.session_id, err);
            "failed"
        }
    };
    queue_session_state(bridge, &done.session_id, final_state);
}

/// Ask running sessions to stop, then release their slots.
///
/// Each runner gets a cancellation signal and a bounded grace period: the
/// default runner sends `SIGTERM` (or terminates the child on Windows) and
/// waits before killing it. A runner that ignores the signal is aborted when
/// the grace period expires, and `kill_on_drop` prevents an orphan process.
async fn stop_running_sessions(bridge: &mut Bridge, running: &mut HashMap<String, RunningSession>) {
    for session in running.values() {
        session.stop.cancel();
    }

    let deadline = tokio::time::Instant::now() + SESSION_TASK_SHUTDOWN_GRACE;
    for (session_id, mut session) in running.drain() {
        if tokio::time::timeout_at(deadline, &mut session.handle)
            .await
            .is_err()
        {
            tracing::warn!(
                session_id = %session_id,
                "session did not stop within the grace period; aborting its task"
            );
            session.handle.abort();
            let _ = session.handle.await;
        }
        bridge.fail_session(
            &session_id,
            "bridge shut down while the session was running".into(),
        );
    }
}

/// Fetch work, spawn whatever fits, and report capacity.
///
/// The fetch and capacity requests are cancel-safe against shutdown: a stop
/// request does not wait for an in-flight HTTP call. Spawning is not
/// interrupted, because a half-spawned session would leak a capacity slot.
async fn assignment_tick(
    bridge: &mut Bridge,
    stop: &BridgeStopHandle,
    session_base: &Path,
) -> Vec<SpawnedSession> {
    let mut spawned = Vec::new();

    let fetched = tokio::select! {
        result = bridge.fetch_assignments() => result,
        () = stop.wait() => return spawned,
    };

    match fetched {
        Ok(0) => {}
        Ok(count) => tracing::info!(count, "fetched bridge assignments"),
        Err(err) => tracing::warn!("failed to fetch bridge assignments: {err}"),
    }

    while let Some(assignment) = bridge.take_assignment() {
        // Claim after taking the slot and before creating any resources. A
        // claim is a compare-and-set: another worker may have won the race,
        // in which case there is no session to run and the slot is released.
        match bridge.claim_assignment(&assignment).await {
            Ok(ClaimOutcome::Claimed) => {}
            Ok(ClaimOutcome::Lost) => {
                tracing::info!(
                    assignment_id = %assignment.assignment_id,
                    session_id = %assignment.session_id,
                    "assignment was already claimed or no longer exists; skipping"
                );
                bridge.release_assignment_slot();
                continue;
            }
            Err(err) => {
                tracing::warn!(
                    assignment_id = %assignment.assignment_id,
                    session_id = %assignment.session_id,
                    error = %err,
                    "failed to claim bridge assignment"
                );
                bridge.fail_session(
                    &assignment.session_id,
                    format!("assignment claim failed: {err}"),
                );
                continue;
            }
        }

        match bridge.spawn_session(&assignment).await {
            Ok(result) => {
                tracing::info!(
                    session_id = %result.session_id,
                    work_dir = %result.work_dir.display(),
                    "spawned bridge session"
                );
                // The runner is about to start this session's child, so the
                // spawn edge is complete. Drive the validated state machine
                // from Spawning to Running before any permission request can
                // arrive from the child.
                if let Err(error) = bridge.mark_session_running(&result.session_id) {
                    tracing::warn!(
                        session_id = %result.session_id,
                        error = %error,
                        "could not record the session as running"
                    );
                }
                // Announce the transition the same way `finish_session`
                // announces completion; the launcher flushes it when the
                // tick returns.
                queue_session_state(bridge, &result.session_id, "running");
                spawned.push(SpawnedSession {
                    session_dir: session_base.join(&result.session_id),
                    session_id: result.session_id,
                    work_dir: result.work_dir,
                    prompt: assignment.prompt,
                });
            }
            Err(err) => {
                tracing::warn!(
                    session_id = %assignment.session_id,
                    error = %err,
                    "failed to spawn bridge session"
                );
                // Frees the capacity slot so the next assignment can be taken.
                bridge.fail_session(&assignment.session_id, err);
            }
        }
    }

    if stop.is_stopped() {
        return spawned;
    }

    let reported = tokio::select! {
        result = bridge.report_capacity_to_server() => result,
        () = stop.wait() => return spawned,
    };
    if let Err(err) = reported {
        tracing::warn!("failed to report bridge capacity: {err}");
    }

    spawned
}

/// Register with bounded exponential backoff, giving up at shutdown.
async fn register_with_retry(bridge: &Bridge, stop: &BridgeStopHandle) -> Result<()> {
    let mut delay = Duration::from_millis(500);
    let mut last_error = String::new();

    for attempt in 1..=REGISTRATION_ATTEMPTS {
        let registered = tokio::select! {
            result = bridge.register() => result,
            () = stop.wait() => {
                return Err(anyhow::anyhow!(
                    "control-plane registration cancelled by shutdown"
                ));
            }
        };

        match registered {
            Ok(()) => {
                tracing::info!(
                    attempt,
                    worker_epoch = bridge.worker_epoch(),
                    "bridge registered with the control plane"
                );
                return Ok(());
            }
            Err(err) => last_error = err,
        }

        if attempt < REGISTRATION_ATTEMPTS {
            tracing::warn!(
                attempt,
                error = %last_error,
                retry_in_ms = delay.as_millis(),
                "bridge registration failed; retrying"
            );
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = stop.wait() => {
                    return Err(anyhow::anyhow!(
                        "control-plane registration cancelled by shutdown"
                    ));
                }
            }
            delay = (delay * 2).min(Duration::from_secs(10));
        }
    }

    Err(anyhow::anyhow!(
        "control-plane registration failed after {REGISTRATION_ATTEMPTS} attempts: {last_error}"
    ))
}

/// Whether a bridge/gateway stop signal is being handled by its own
/// shutdown path.
///
/// The startup orchestrator installs a process-wide SIGTERM handler; without
/// this flag both listeners fire, and whichever runs first wins — the global
/// handler's `process::exit` preempted the bridge's graceful stop
/// (`stop_running_sessions`), orphaning session subprocesses that keep
/// executing agent turns while the control plane shows them running forever.
pub static BRIDGE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Wait for Ctrl+C, or SIGTERM on Unix, to request a graceful bridge stop.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(err) => {
                tracing::warn!("cannot listen for SIGTERM ({err}); waiting for Ctrl+C only");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                match result {
                    Ok(()) => tracing::info!("Ctrl+C received — stopping bridge"),
                    Err(err) => tracing::warn!("Ctrl+C listener failed: {err}"),
                }
            }
            _ = terminate.recv() => tracing::info!("SIGTERM received — stopping bridge"),
        }
    }

    #[cfg(not(unix))]
    {
        match tokio::signal::ctrl_c().await {
            Ok(()) => tracing::info!("Ctrl+C received — stopping bridge"),
            Err(err) => tracing::warn!("Ctrl+C listener failed: {err}"),
        }
    }
}

/// Rewrite an HTTP control-plane URL to its WebSocket scheme.
///
/// The path is kept as-is; deployments whose gateway lives on a different
/// path should pass `--transport-url` explicitly.
#[must_use]
pub fn derive_transport_url(control_plane_url: &str) -> String {
    let trimmed = control_plane_url.trim_end_matches('/');
    match (
        trimmed.strip_prefix("https://"),
        trimmed.strip_prefix("http://"),
    ) {
        (Some(rest), _) => format!("wss://{rest}"),
        (None, Some(rest)) => format!("ws://{rest}"),
        (None, None) => trimmed.to_string(),
    }
}

fn optional_string(arg: Option<&str>, env: Option<String>) -> Option<String> {
    arg.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            env.map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
}

fn optional_path(arg: Option<PathBuf>, env: Option<String>) -> Option<PathBuf> {
    arg.or_else(|| optional_string(None, env).map(PathBuf::from))
}

const fn is_websocket(transport: &str) -> bool {
    transport.eq_ignore_ascii_case("websocket") || transport.eq_ignore_ascii_case("ws")
}

fn is_websocket_url(url: &str) -> bool {
    url.starts_with("ws://") || url.starts_with("wss://")
}

#[cfg(test)]
mod tests;
