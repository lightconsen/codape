//! Firing hooks: the lifecycle points a command path queues and the loop
//! drains, and the two release/upgrade paths that read them.
//!
//! Sixth slice of the `impl ReplLoop` split.

use super::ReplLoop;
use std::sync::Arc;

impl ReplLoop {
    /// Fire a lifecycle hook that a synchronous command path queued.
    ///
    /// The pending value is taken before the await, so a hook that fails is
    /// not replayed on a later turn and a successful one fires exactly once.
    pub(super) async fn drain_pending_setup_hook(&mut self) {
        let Some(command) = self.host.pending_setup.take() else {
            return;
        };
        let Some(ref engine) = self.host.session.engine else {
            return;
        };
        let mut context = std::collections::HashMap::new();
        context.insert("command".to_string(), command.clone());
        let result = engine
            .fire_lifecycle_hook(codape_hooks::HookEvent::Setup.as_str(), &command, &context)
            .await;
        if !result.errors.is_empty() {
            tracing::warn!(errors = ?result.errors, "Setup hook errors");
        }
    }

    /// Carry out work a synchronous command queued.
    ///
    /// The pending value is taken before the await, so a failed install is not
    /// retried on the next turn, and the report is returned rather than
    /// printed: every display path already has the command's output in hand
    /// and appends this.
    pub(super) async fn drain_pending_deferred(&mut self) -> Option<String> {
        match self.host.pending_deferred.take()? {
            codape_commands::CommandDeferred::PluginInstall { source } => Some(
                codape_session::host_structs::SessionHost::install_plugin_from(
                    &self.host.cwd,
                    &source,
                )
                .await,
            ),
            codape_commands::CommandDeferred::McpAdd {
                name,
                target,
                remote,
            } => Some(codape_session::host_structs::SessionHost::mcp_add(
                &self.host.cwd,
                &name,
                &target,
                remote,
            )),
            codape_commands::CommandDeferred::McpRemove { name } => Some(
                codape_session::host_structs::SessionHost::mcp_remove(&self.host.cwd, &name),
            ),
            codape_commands::CommandDeferred::McpTest { name } => Some(
                codape_session::host_structs::SessionHost::mcp_test(&self.host.cwd, &name).await,
            ),
            codape_commands::CommandDeferred::HookFire { event } => {
                Some(self.fire_test_hook(&event).await)
            }
            codape_commands::CommandDeferred::Upgrade => Some(Self::upgrade().await),
            codape_commands::CommandDeferred::ReleaseNotes => Some(Self::release_notes().await),
        }
    }

    /// Fire one lifecycle event at the hooks this session installed.
    ///
    /// This is what `/hooks test <event>` asks for. It uses the executor the
    /// session built at startup, so the answer is about the hooks that are
    /// actually installed — the only version of the question that means
    /// anything, since rewriting the file would not reach them.
    ///
    /// It cannot say how many hooks matched: [`HookFireResult`] reports
    /// outcomes, not counts, and an event with no hook and an event whose hook
    /// said nothing both come back empty.
    async fn fire_test_hook(&self, event: &str) -> String {
        let Some(ref engine) = self.host.session.engine else {
            return format!("No session engine, so the '{event}' hook cannot be fired.");
        };
        Self::fire_hook_for_test(
            engine.hook_executor(),
            event,
            &engine.session().session_id.to_string(),
        )
        .await
    }

    /// The body of `/hooks test`, taking the executor rather than the engine.
    ///
    /// Split out so the TUI path can move the `Arc` into a spawned task — the
    /// engine itself cannot be moved, but the executor it exposes can.
    pub(super) async fn fire_hook_for_test(
        executor: Arc<dyn codape_core::hook_executor::HookExecutor + Send + Sync>,
        event: &str,
        session_id: &str,
    ) -> String {
        let mut context = std::collections::HashMap::new();
        context.insert("hook_event_name".to_string(), event.to_string());
        context.insert("session_id".to_string(), session_id.to_string());
        let result = executor.fire_hook(event, "/hooks test", &context).await;

        if result.failed {
            let detail = if result.errors.is_empty() {
                "it could not be run or its output could not be parsed".to_string()
            } else {
                result.errors.join("; ")
            };
            format!("'{event}' failed: {detail}")
        } else if result.errors.is_empty() {
            format!(
                "'{event}' fired cleanly. No hook answered it, or the ones that ran had \
                 nothing to say."
            )
        } else {
            format!("'{event}' fired with errors: {}", result.errors.join("; "))
        }
    }

    /// Install the latest release over this binary.
    ///
    /// The same updater `codape update` runs, so `/upgrade` and the
    /// subcommand cannot disagree about which release is current, where the
    /// checksum comes from, or which install origins are refused. It runs on
    /// the session's runtime rather than exiting the process: a person who
    /// asked from inside a session gets the report there.
    pub(super) async fn upgrade() -> String {
        use crate::self_update;
        let report =
            match self_update::update(self_update::UpdateOptions { check_only: false }).await {
                Ok(report) => report,
                Err(error) => return format!("Update failed: {error}"),
            };
        if let Some(path) = &report.installed {
            format!(
                "Updated {} -> {} at {}.\nRestart the session to run the new binary.",
                report.current,
                report.latest.as_deref().unwrap_or("the latest release"),
                path.display()
            )
        } else {
            match (report.update_available, &report.latest) {
                (true, Some(latest)) => format!(
                    "New version available: {latest} (current: {}), but nothing was written.",
                    report.current
                ),
                (true, None) => "A newer version may be available; the release lookup did not \
                                 return one."
                    .to_string(),
                (false, Some(latest)) => format!("Codape is up to date ({latest})."),
                (false, None) => "Codape is up to date.".to_string(),
            }
        }
    }

    /// Print the published notes of the latest release.
    ///
    /// The same lookup and mirror override the updater uses, through
    /// [`crate::self_update::latest_notes`]. A release whose body is empty
    /// says so instead of printing a blank answer, and a release with no
    /// body field at all is the same case from this side.
    pub(super) async fn release_notes() -> String {
        let client = match reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .build()
        {
            Ok(client) => client,
            Err(error) => return format!("Could not build the HTTP client: {error}"),
        };
        match crate::self_update::latest_notes(&client, &crate::self_update::api_base()).await {
            Ok((tag, Some(notes))) => format!("{tag}\n\n{notes}"),
            Ok((tag, None)) => {
                format!("{tag} publishes no notes: the release body is empty.")
            }
            Err(error) => format!("Could not read the latest release: {error}"),
        }
    }
}
