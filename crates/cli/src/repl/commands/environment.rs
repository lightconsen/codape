//! The local-environment slash commands: /workspace, /trust,
//! /keybindings, /recover, /update-check, and /feedback. Split out of
//! commands.rs; the dispatcher and the remaining handlers stay there.

use crate::repl::ReplLoop;

impl ReplLoop {
    /// Handle /workspace command — switch or show current workspace directory.
    pub fn handle_workspace_command(&mut self, args: &[String]) -> String {
        if args.is_empty() {
            return format!("Current workspace: {}", self.host.cwd);
        }
        let path = &args[0];
        let expanded = if let Some(stripped) = path.strip_prefix('~') {
            if let Some(home) = home::home_dir() {
                home.join(stripped).to_string_lossy().to_string()
            } else {
                return "Could not expand ~ path.".into();
            }
        } else {
            path.clone()
        };
        let target = std::path::Path::new(&expanded);
        if !target.exists() {
            return format!("Workspace path does not exist: {expanded}");
        }
        if !target.is_dir() {
            return format!("Path is not a directory: {expanded}");
        }
        let abs = target
            .canonicalize()
            .unwrap_or_else(|_| target.to_path_buf());
        let old = std::mem::replace(&mut self.host.cwd, abs.to_string_lossy().to_string());
        format!("Workspace switched: {old} → {}", self.host.cwd)
    }

    /// Handle /trust — report or change this workspace's trust decision.
    ///
    /// The decision is what lets a repository's `.codape/settings.json` bring
    /// `hooks`, `permissions.allow` and `mcp_servers`. Changing it does not
    /// reload the running session: the hooks were installed at startup, and
    /// pretending otherwise would show a decision the process is not honouring.
    pub fn handle_trust_command(&self, args: &[String]) -> String {
        self.handle_trust_command_at(args, &codape_config::config_home())
    }

    /// `/trust` against a given config home. The seam exists so a test can
    /// read and write a trust record without touching the real one.
    pub fn handle_trust_command_at(&self, args: &[String], config_dir: &std::path::Path) -> String {
        let record_path = codape_config::trust_record_path(config_dir);
        let mut record = codape_config::TrustRecord::load(&record_path);
        let key = self.host.cwd.clone();

        match args.first().map(String::as_str) {
            None => {
                let request = self.workspace_trust_request();
                let standing = match record.decision(&key) {
                    Some(true) => "trusted".to_string(),
                    Some(false) => "not trusted".to_string(),
                    None => "no decision recorded".to_string(),
                };
                if request.is_empty() {
                    format!(
                        "Workspace {}: {standing}. Its settings grant nothing that needs a \
                         decision (no hooks, no allow rules, no MCP servers).",
                        self.host.cwd
                    )
                } else {
                    format!(
                        "Workspace {}: {standing}. Its settings carry {}.\n\
                         Use /trust yes or /trust no to change it; this session keeps the \
                         decision it started with.",
                        self.host.cwd,
                        request.summary()
                    )
                }
            }
            Some("yes" | "on" | "true") => {
                record.set(&key, true);
                match record.save(&record_path) {
                    Ok(()) => format!(
                        "Workspace {} is trusted. Restart to apply settings that were \
                         withheld at startup.",
                        self.host.cwd
                    ),
                    Err(error) => format!("Could not save the trust record: {error}"),
                }
            }
            Some("no" | "off" | "false" | "forget") => {
                let changed = codape_config::forget(&mut record, &key);
                if !changed {
                    return format!("Workspace {} had no recorded decision.", self.host.cwd);
                }
                match record.save(&record_path) {
                    Ok(()) => format!(
                        "Workspace {} is no longer trusted. Restart to stop applying its \
                         hooks, allow rules and MCP servers.",
                        self.host.cwd
                    ),
                    Err(error) => format!("Could not save the trust record: {error}"),
                }
            }
            Some(other) => format!("Usage: /trust [yes|no] (got '{other}')"),
        }
    }

    /// What this workspace's own settings would grant if it were trusted.
    ///
    /// Read from the files rather than from the resolved settings: the resolved
    /// view has the untrusted keys already removed, so it cannot describe what
    /// a decision would cover.
    pub fn workspace_trust_request(&self) -> codape_config::TrustRequest {
        let mut request = codape_config::TrustRequest::default();
        for name in ["settings.json", "settings.local.json"] {
            let path = std::path::Path::new(&self.host.cwd)
                .join(".codape")
                .join(name);
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
                continue;
            };
            request = request.union(&codape_config::TrustRequest::from_settings_json(&value));
        }
        request
    }

    /// Handle /keybindings — what the shortcuts are and where they came from.
    ///
    /// The table is the session's live keymap, not the defaults: a binding the
    /// person wrote is shown as it was applied (including the ones that were
    /// rejected, which appear as notes). A command that printed only the file
    /// would tell them what they wrote, not what the session does.
    pub fn handle_keybindings_command(&self) -> String {
        use std::fmt::Write as _;

        let mut output = String::from("Keybindings");
        if self.ui.keybinding_sources.is_empty() {
            output.push_str("\nSources: built-in defaults only\nNo keybindings.json was found at ");
            let _ = writeln!(
                output,
                "{} or {}.",
                codape_config::config_home()
                    .join("keybindings.json")
                    .display(),
                std::path::Path::new(&self.host.cwd)
                    .join(".codape/keybindings.json")
                    .display()
            );
        } else {
            output.push_str("\nSources (applied in this order):");
            for path in &self.ui.keybinding_sources {
                let _ = write!(output, "\n  {}", path.display());
            }
        }
        if !self.ui.keybinding_notes.is_empty() {
            let _ = write!(
                output,
                "\n\n{} problem(s) in the files:",
                self.ui.keybinding_notes.len()
            );
            for note in &self.ui.keybinding_notes {
                let _ = write!(output, "\n  {note}");
            }
        }
        output.push_str("\n\nShortcuts:");
        for (action, strokes) in self.ui.keybindings.table() {
            let keys = if strokes.is_empty() {
                "(unbound)".to_string()
            } else {
                strokes.join(", ")
            };
            let _ = write!(
                output,
                "\n  {:<28} {:<32} {}",
                action.as_str(),
                keys,
                action.context().as_str()
            );
        }
        output.push_str(
            "\n\nRebind with keybindings.json: \
             {\"bindings\":[{\"context\":\"Chat\",\"bindings\":{\"ctrl+o\":\"app:toggleToolOutput\"}}]}. \
             A key assigned to another action moves it; `null` removes a binding.",
        );
        output
    }

    /// Handle /recover command — restore session from crash recovery snapshot.
    pub fn handle_recover_command(&self) -> String {
        let Some(state) = codape_session::recovery::load(&self.host.cwd) else {
            return "No recovery snapshot found.".into();
        };
        format!(
            "Recovery snapshot found: session={}, messages={}, last_input='{}', saved_at={}",
            state.session_id, state.message_count, state.last_input, state.saved_at
        )
    }

    /// Handle /update-check command — check for new versions.
    pub async fn handle_update_check_command(&self) -> String {
        crate::version::check_for_updates()
            .await
            .unwrap_or_else(|| {
                format!(
                    "You are running the latest version ({})",
                    crate::version::CURRENT_VERSION
                )
            })
    }

    /// Handle /feedback command — generate a title for user feedback.
    pub async fn handle_feedback_command(&self, args: &[String]) -> String {
        let text = args.join(" ");
        if text.is_empty() {
            return "Use /feedback <message> to generate a title for your feedback.".into();
        }
        let Some(ref client) = self.host.session.api_client else {
            return "No API client available.".into();
        };
        match codape_core::prompts::generate_session_title(client.as_ref(), &text).await {
            Ok(title) => format!("Feedback title: \"{title}\"\n\nFeedback: {text}"),
            Err(e) => format!("Failed to generate title: {e}"),
        }
    }
}
