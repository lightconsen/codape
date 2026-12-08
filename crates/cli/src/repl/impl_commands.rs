//! What the loop does with a slash command's result: the effects it applies
//! to session state, the backfill report, and the diff pane.
//!
//! Fifth slice of the `impl ReplLoop` split.

use super::*;

impl ReplLoop {
    /// Build a QueryRequest for the main agent from current session effects.
    /// Apply effects from a CommandResult to session state.
    pub(super) fn apply_command_effects(&mut self, result: &CommandResult) {
        if let Some(profile) = result.prompt_profile
            && !self.host.session.effects.prompt_profiles.contains(&profile)
        {
            self.host.session.effects.prompt_profiles.push(profile);
        }

        if let Some(ref prompt) = result.override_system_prompt {
            // Override takes precedence: replace the base prompt entirely
            self.host.session.effects.override_system_prompt = Some(prompt.clone());
        } else if let Some(ref prompt) = result.append_system_prompt {
            if let Some(ref existing) = self.host.session.effects.append_system_prompt {
                self.host.session.effects.append_system_prompt =
                    Some(format!("{existing}\n{prompt}"));
            } else {
                self.host.session.effects.append_system_prompt = Some(prompt.clone());
            }
        }

        if let Some(ref ctx) = result.extra_context {
            self.host.session.effects.extra_context.push(ctx.clone());
        }

        if let Some(ref prompt) = result.submit_prompt {
            self.host.session.effects.pending_submit_prompt = Some(prompt.clone());
        }

        if let Some(ref tools) = result.allowed_tools_override {
            self.host.session.effects.allowed_tools_override = Some(tools.clone());
        }
    }

    /// Apply command effects that mutate persistent REPL state.
    pub(super) fn sync_command_state(&mut self, cmd_name: &str, result: &CommandResult) -> bool {
        self.apply_command_effects(result);

        // `/init` is the product's setup action. The registry dispatches it
        // synchronously, while firing a hook is async, so record a successful
        // run here; the async entry points drain it into `HookEvent::Setup`.
        if cmd_name == "init" && !Self::command_result_is_error(result) {
            self.host.pending_setup = Some(format!("/{cmd_name}"));
        }

        // `/backfill-sessions` needs the index handle, which only the CLI
        // holds. The registry reports the request; the write happens here.
        if cmd_name == "backfill-sessions" && result.state_changed {
            self.run_session_backfill();
        }

        // A command that needs the plugin manager or an async installer says
        // so in its result; the entry points carry it out.
        if let Some(deferred) = result.deferred.clone() {
            self.host.pending_deferred = Some(deferred);
        }

        if cmd_name == "vim" && result.state_changed {
            self.ui.vim_mode_enabled = !self.ui.vim_mode_enabled;
            return true;
        }

        if cmd_name == "theme"
            && result.state_changed
            && let Some(theme_name) = result.output.strip_prefix("Theme changed to: ")
        {
            self.ui.current_theme = theme_name.trim().to_string();
            return true;
        }

        false
    }

    /// Write the session index for every transcript in the workspace.
    ///
    /// Best-effort like every other index write: a database that cannot be
    /// opened leaves the transcripts authoritative and the reason is stocked
    /// for the next status line. The report is what `/backfill-sessions`
    /// goes on to show.
    fn run_session_backfill(&mut self) {
        let transcripts = codape_session::session_resume::transcript_dir(&self.host.cwd);
        let db = codape_session::session_resume::sessions_db_path(&self.host.cwd);
        let report = codape_memory::session_index::SessionIndex::open(&db)
            .map_err(|error| error.to_string())
            .and_then(|index| {
                codape_memory::session_backfill::backfill(&index, &self.host.cwd, &transcripts)
                    .map_err(|error| error.to_string())
            });
        self.host.last_backfill = Some(match report {
            Ok(report) => format!(
                "Indexed {} of {} transcript file(s) ({} skipped).",
                report.indexed, report.transcripts, report.skipped
            ),
            Err(error) => format!(
                "Could not write the session index at {}: {error}",
                db.display()
            ),
        });
    }

    /// Append what `/backfill-sessions` actually did to its displayed output.
    ///
    /// The registry answered before the write happened, so its own line says
    /// only that a backfill was requested. Empty for every other command.
    pub(super) fn with_backfill_report(&mut self, cmd_name: &str, output: &str) -> String {
        if cmd_name != "backfill-sessions" {
            return output.to_string();
        }
        match self.host.last_backfill.take() {
            Some(report) => format!("{output}\n{report}"),
            None => output.to_string(),
        }
    }

    /// Whether a command result is the registry's error shape.
    ///
    /// `CommandResult` has no `is_error` flag; `CommandResult::error` is
    /// identified by its `Error: ` prefix, which is what the transcript and
    /// the protocol already show.
    fn command_result_is_error(result: &CommandResult) -> bool {
        result.output.starts_with("Error: ")
    }

    /// Run `/diff` and put the result in the split pane.
    ///
    /// The registry already runs git and returns the text; what the pane adds
    /// is the per-line classification, which the renderer needs to colour an
    /// added line apart from a removed one. A failure goes to the transcript
    /// instead of an empty coloured pane.
    pub(super) fn show_diff_pane(&self, ui_state: &mut codape_ui::state::UiState, args: &[String]) {
        let result = self
            .host
            .commands
            .execute("diff", &self.build_context(), args);
        if Self::command_result_is_error(&result) {
            ui_state.notifications.err("Could not read a diff");
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: result.output.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            return;
        }

        let stat = codape_ui::diff::stat(&codape_ui::diff::parse_unified(&result.output));
        // Through the tab shelf, so a diff opened after a file (or after an
        // earlier diff) is a second view rather than a replacement: the pane
        // remembers what it was showing and the tab keys can return to it.
        ui_state.pane_show(format!("diff  {}", stat.summary()), result.output, true);
        ui_state.layout_mode = codape_ui::state::LayoutMode::HorizontalSplit { left_percent: 50 };
        let summary = stat.summary();
        ui_state
            .notifications
            .success(format!("{summary} (PgUp/PgDn to scroll)"));
        self.persist_interactive_snapshot(ui_state);
    }
}
