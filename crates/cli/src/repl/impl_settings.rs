//! The settings a session runs with, as the person changes them: the model
//! picker, effort, the output ceiling, worktree mode.
//!
//! Second slice of the `impl ReplLoop` split.

use super::{ModelId, QueryEngine, ReplLoop, output_ceiling};

impl ReplLoop {
    pub(super) fn open_model_picker(&self, ui_state: &mut codape_ui::state::UiState) {
        let current = self.host.model.current.0.clone();
        let mut models = vec![ModelId::opus().0, ModelId::sonnet().0, ModelId::haiku().0];
        if !models.contains(&current) {
            models.insert(0, current.clone());
        }
        let picker = codape_ui::overlay::ModelPicker::new(
            models,
            &current,
            self.host
                .model
                .reasoning_effort
                .map(|effort| effort.as_str().to_string()),
        );
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::ModelPicker(picker));
    }

    /// Open a one-line field whose answer is a roster name.
    ///
    /// `initial` is what the field starts with — the current name for a rename,
    /// nothing for a group. Clearing it to empty and pressing Enter is how the
    /// name is taken off, which is why the field's emptiness has to mean "none"
    /// rather than "a name of zero characters".
    pub(super) fn open_agent_name_field(
        id: &str,
        prompt: &str,
        initial: &str,
        kind: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::TextInput(
                codape_ui::overlay::TextInput::new(prompt, initial, format!("{kind}:{id}")),
            ));
    }

    /// Record what a roster field was answered with.
    ///
    /// The key is `<rename|group>:<agent-id>` — the same split the rows use —
    /// so the dialog does not need its own overlay variant for each question.
    /// An empty answer removes the name or group rather than storing one, and
    /// a removal that removes nothing still says so: silence after Enter reads
    /// as a keypress the session did not receive.
    pub(super) fn save_roster_name(
        &mut self,
        key: &str,
        text: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        let Some((kind, id)) = key.split_once(':') else {
            return;
        };
        let id = id.to_string();
        let value = codape_session::session_lists::clean_name(text);
        match kind {
            "rename" => {
                if let Some(name) = &value {
                    self.host
                        .agents
                        .agent_names
                        .insert(id.clone(), name.clone());
                    ui_state
                        .notifications
                        .success(format!("Agent {id} is now called {name}."));
                } else {
                    self.host.agents.agent_names.remove(&id);
                    ui_state
                        .notifications
                        .info(format!("Agent {id} goes by its id again."));
                }
            }
            "group" => {
                if let Some(group) = &value {
                    self.host
                        .agents
                        .agent_groups
                        .insert(id.clone(), group.clone());
                    ui_state
                        .notifications
                        .success(format!("Agent {id} is in group {group}."));
                } else {
                    self.host.agents.agent_groups.remove(&id);
                    ui_state
                        .notifications
                        .info(format!("Agent {id} is in no group."));
                }
            }
            _ => {}
        }
    }

    /// Open the reasoning-effort slider on the session's current level.
    ///
    /// The model picker can change this too, but that dialog asks a question
    /// with two answers. The slider is the one-answer version: the moment a
    /// turn is slower than the person wants, or a problem looks harder than
    /// the level they are on.
    pub(super) fn open_effort_slider(&self, ui_state: &mut codape_ui::state::UiState) {
        let slider = codape_ui::overlay::EffortSlider::new(
            self.host
                .model
                .reasoning_effort
                .map(|effort| effort.as_str().to_string()),
        );
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::EffortSlider(slider));
    }

    /// Set the session's reasoning effort, on the REPL and on the engine.
    ///
    /// The engine is where it takes effect: it builds a fresh request context
    /// per turn, so a value set here reaches the next request even though the
    /// client was built at startup. `None` turns thinking back off, which is
    /// what the picker's "off" entry means.
    pub(super) fn apply_reasoning_effort(&mut self, effort: Option<&str>) {
        let parsed = effort.and_then(codape_core::api_client::ReasoningEffort::parse);
        self.host.model.reasoning_effort = parsed;
        if let Some(ref mut engine) = self.host.session.engine {
            engine.set_reasoning_effort(parsed);
        }
    }

    /// `/effort` — report the session's effort with no argument, set it with one.
    ///
    /// The set path goes through `apply_reasoning_effort`, which is the same
    /// call the picker makes, so the two cannot disagree about what an effort
    /// level is.
    pub(super) fn apply_effort_command(
        &mut self,
        args: &[String],
        ui_state: &mut codape_ui::state::UiState,
    ) {
        match args.first().map(|arg| arg.to_lowercase()) {
            None => {
                let current = self
                    .host
                    .model
                    .reasoning_effort
                    .map_or_else(|| "off".to_string(), |effort| effort.as_str().to_string());
                ui_state.notifications.info(format!(
                    "Reasoning effort: {current} (off|low|medium|high|xhigh|max)"
                ));
            }
            Some(level) if level == "off" || level == "none" => {
                self.apply_reasoning_effort(None);
                ui_state.notifications.success("Reasoning effort: off");
            }
            Some(level) => {
                if codape_core::api_client::ReasoningEffort::parse(&level).is_some() {
                    self.apply_reasoning_effort(Some(&level));
                    ui_state
                        .notifications
                        .success(format!("Reasoning effort: {level}"));
                } else {
                    ui_state.notifications.warn(format!(
                        "Unknown effort '{level}': expected off, low, medium, high, xhigh or max"
                    ));
                }
            }
        }
    }

    /// Apply `CODAPE_MAX_TOKENS`, clamped to half the model's context window.
    ///
    /// A named agent definition that set its own limit wins: the environment
    /// is ambient, the definition was written for this session.
    ///
    /// The clamp is what keeps a raised ceiling safe. A request carries
    /// `input + max_tokens`, and a ceiling at or above the whole window fails
    /// on the very first request — before compaction has anything to compact,
    /// so there is no recovery path. Half the window is the boundary between
    /// "rejected once and recoverable by compacting" and "no context size
    /// would make this request acceptable".
    ///
    /// A ceiling above the compaction reserve does cost something: a request
    /// sent at the `auto` line can be rejected, learned from, compacted, and
    /// retried. That is the price of asking for more output room than the
    /// default reserve accounts for, and it is why this is opt-in rather than
    /// the default.
    pub(super) fn apply_output_ceiling(&mut self) {
        if self.host.model.max_tokens_from_agent {
            return;
        }
        // The engine already knows its window through the resolver the CLI
        // installed, which also covers settings and experiment values. A
        // `ReplLoop` built without an engine only has the environment and the
        // built-in table, which is the next best thing.
        let window = match self.host.session.engine {
            Some(ref engine) => engine.context_window(),
            None => output_ceiling::window_for(&self.host.model.current),
        };
        let ceiling = output_ceiling::resolve_ceiling(QueryEngine::DEFAULT_MAX_TOKENS, window);
        self.host.model.max_tokens = ceiling;
        if let Some(ref mut engine) = self.host.session.engine {
            engine.set_max_tokens(ceiling);
        }
    }

    /// Create a worktree and move the session into it.
    ///
    /// The base is the session's configured directory (`--directory` or the
    /// process cwd), not `std::env::current_dir()`: the two differ whenever a
    /// caller configured the session explicitly, and using the process cwd
    /// created the worktree from the wrong repository.
    pub(super) fn enter_worktree_mode(&mut self) {
        let base = std::path::PathBuf::from(&self.host.cwd);
        self.enter_worktree_mode_for(&base);
    }

    /// The same, for a named repository.
    ///
    /// Split out because the flag works from the process's working directory,
    /// which a test cannot change.
    fn enter_worktree_mode_for(&mut self, base: &std::path::Path) {
        use codape_core::worktree::{WorktreeConfig, WorktreeManager};

        let base = base.to_path_buf();

        let config = WorktreeConfig {
            base_dir: base.join(".codape").join("worktrees"),
            ..WorktreeConfig::default()
        };
        let mut manager = WorktreeManager::new(config);
        let created = match manager.create_worktree(&base, None) {
            Ok(created) => created,
            Err(error) => {
                // The alternative is pretending, which is what this used to do.
                tracing::error!(
                    "could not create a worktree for --worktree: {error} — refusing to run \
                     isolated-mode work in the checkout instead"
                );
                let message = format!(
                    "could not create a worktree: {error}\n\
                     --worktree isolates the session in its own checkout; without one the \
                     session would edit this checkout, so it has stopped."
                );
                eprintln!("{message}");
                // Headless mode does not read `running`; `run_headless` checks
                // this instead, so a failed `--worktree` cannot fall back to
                // the original checkout in `-p` mode.
                self.host.setup_error = Some(message);
                self.host.running = false;
                return;
            }
        };

        if let Some(ref mut engine) = self.host.session.engine {
            let mut session = engine.session().clone();
            session.active_worktree = Some(codape_core::state::WorktreeState {
                path: created.path.clone(),
                base: created.branch.clone(),
                has_changes: false,
            });
            // The engine builds the model's prompt context from `session.cwd`,
            // so leaving it at the original checkout would tell the model to
            // work there while the tools ran in the worktree.
            session.cwd.clone_from(&created.path);
            engine.set_session(session);
        }

        // The tools have to run there too, or the session is isolated in name
        // only.
        if let Some(ref dispatcher) = self.host.agents.dispatcher {
            dispatcher.set_cwd(created.path.clone());
        }
        self.host.cwd = created.path.to_string_lossy().to_string();
        tracing::info!(
            worktree = %created.path.display(),
            branch = %created.branch,
            "--worktree: the session runs in a worktree of its own"
        );
    }

    /// List directory contents as a simple string.
    pub(super) fn list_directory_contents(path: &std::path::Path) -> String {
        let mut entries = Vec::new();
        if let Ok(dir) = std::fs::read_dir(path) {
            for entry in dir.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let meta = entry.metadata();
                let kind = meta
                    .as_ref()
                    .map_or("?", |m| if m.is_dir() { "d" } else { "f" });
                entries.push(format!("  [{kind}] {name}"));
            }
        }
        entries.join("\n")
    }
}
