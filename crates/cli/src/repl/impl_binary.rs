//! The two host methods that are about this binary rather than the session:
//! updating it, and reading its release notes.
//!
//! They stay in the CLI because `self_update` replaces the executable and has
//! no meaning inside a session crate.

use super::ReplLoop;

impl ReplLoop {
    /// Carry out work a synchronous command queued.
    ///
    /// The pending value is taken before the await, so a failed install is not
    /// retried on the next turn, and the report is returned rather than
    /// printed: every display path already has the command's output in hand
    /// and appends this.
    pub async fn drain_pending_deferred(&mut self) -> Option<String> {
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
                Some(self.host.fire_test_hook(&event).await)
            }
            codape_commands::CommandDeferred::Upgrade => Some(Self::upgrade().await),
            codape_commands::CommandDeferred::ReleaseNotes => Some(Self::release_notes().await),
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
