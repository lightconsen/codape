//! The REPL's CLI configuration: the builder methods the entry points use
//! to assemble a session from flags, plugins and settings, and
//! `apply_cli_config`'s one pass that turns all of it into live state.
//! Split out of the REPL monolith (6.5).

use codape_core::permissions::PermissionMode;
use codape_core::types::ModelId;
use std::sync::Arc;

use codape_session::engine_factory::apply_engine_flag_behaviours;
use codape_session::runtime_tools::PluginLspDefaults;
use codape_session::session_lifecycle::{
    count_configured_hooks, mods_startup_line, strip_agent_hooks,
};
// The orchestrator builds these before the REPL loop exists and wires
// them into the registry; keep them reachable at the `repl` path.
impl super::ReplLoop {
    // ─── CLI Configuration Builder Methods ──────────────────────────────────

    pub const fn with_skip_permissions(&mut self, skip: bool) {
        self.host.permissions.skip = skip;
    }

    pub const fn with_permission_mode(&mut self, mode: Option<PermissionMode>) {
        self.host.permissions.mode = mode;
    }

    pub fn with_permission_rules(
        &mut self,
        permissions: Option<codape_config::PermissionsSettings>,
    ) {
        self.host.permissions.rules = permissions;
        self.host.permissions.rules_installed = false;
    }

    pub fn with_hooks(&mut self, hooks: Option<serde_json::Value>) {
        self.host.hooks.settings = hooks;
    }

    pub fn with_hook_layers(&mut self, layers: Option<codape_config::settings::HookLayers>) {
        self.host.hooks.layers = layers;
    }

    pub fn with_protocol_sink(
        &mut self,
        sink: Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>>,
    ) {
        self.host.protocol_sink = sink;
    }

    /// Whether a mod runtime that can answer a button press is installed.
    ///
    /// The stream-json handshake advertises the `mod_ui` capability from this:
    /// a host may press a button only if there is a worker behind it to wake.
    pub(crate) const fn has_mod_ui(&self) -> bool {
        self.mod_ui.ui_handle.is_some()
    }

    /// The permission mode this run started in, spelled the way `--permissions`
    /// takes it.
    ///
    /// Read from the engine's live checker rather than recomputed from arguments,
    /// because the arguments are not the truth: settings, the ancestor walk and
    /// `--dangerously-skip-permissions` have all been applied by now. A host is
    /// told what this run will actually do with a tool it would otherwise ask
    /// about, and `None` (no engine yet) omits the key instead of guessing.
    pub(crate) fn effective_permission_mode(&self) -> Option<String> {
        let engine = self.host.session.engine.as_ref()?;
        let checker = engine.permission_checker();
        let mode = checker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode();
        Some(mode.to_string())
    }

    /// Declare the surface mods should see, and whether this loop is interactive.
    ///
    /// Set by the orchestrator from `--surface` / `CODAPE_SURFACE` alongside the
    /// interactive flag, before `apply_cli_config` builds the mod runtime that
    /// reads them.
    pub fn with_surface(
        &mut self,
        declared: Option<String>,
        interactive: bool,
        press_channel: bool,
    ) {
        self.surface_claim = declared;
        self.interactive = interactive;
        self.press_channel = press_channel;
    }

    /// The surface a headless run reports to mods.
    ///
    /// The id is the host's to claim (it knows whether it is an editor panel or a
    /// web backend); the capabilities are the run's to derive, because they describe
    /// what this process can deliver rather than what is watching. `activatable` is
    /// whether a press has a channel back in — the stream-json control line — and a
    /// headless run never reports a mouse or a picture, since it draws neither.
    pub(crate) fn headless_surface(
        declared: Option<&str>,
        activatable: bool,
    ) -> codape_core::surface::SurfaceDescriptor {
        let id = declared.unwrap_or(codape_core::surface::SurfaceId::TERMINAL);
        codape_core::surface::SurfaceDescriptor::new(
            id,
            codape_core::surface::SurfaceCapabilities::headless(activatable),
        )
        .unwrap_or_else(|error| {
            // `--surface` validates at parse time, so reaching here means an
            // internal caller passed a bad id. Falling back keeps a mis-declared
            // surface a rendering question rather than a crash.
            tracing::warn!(%error, "invalid surface id; reporting the terminal");
            codape_core::surface::SurfaceDescriptor {
                id: codape_core::surface::SurfaceId::terminal(),
                capabilities: codape_core::surface::SurfaceCapabilities::headless(activatable),
            }
        })
    }

    pub const fn with_headless_permission_control(&mut self, enabled: bool) {
        self.host.permissions.headless_control = enabled;
    }

    #[cfg(test)]
    pub(crate) const fn headless_permission_control(&self) -> bool {
        self.host.permissions.headless_control
    }

    pub const fn with_no_persistence(&mut self, no_persist: bool) {
        self.host.options.no_persistence = no_persist;
    }

    pub const fn with_no_slash_commands(&mut self, no_slash: bool) {
        self.host.options.no_slash_commands = no_slash;
    }

    pub fn with_custom_command_dirs(&mut self, dirs: &[std::path::PathBuf]) -> Vec<String> {
        let mut registered = Vec::new();
        for dir in dirs {
            for name in codape_commands::custom_commands::register_markdown_commands(
                dir,
                &mut self.host.commands,
            ) {
                tracing::debug!(%name, dir = %dir.display(), "registered custom command");
                registered.push(name);
            }
        }
        registered
    }

    pub fn with_skills(&mut self, skills: Vec<codape_plugins::skills::Skill>) {
        self.host.skills = skills;
    }

    pub fn with_json_schema(&mut self, schema: Option<String>) {
        self.host.options.json_schema = schema;
    }

    pub const fn with_max_budget_usd(&mut self, budget: Option<f64>) {
        self.host.options.max_budget_usd = budget;
    }

    pub const fn with_max_turns(&mut self, turns: Option<u32>) {
        self.host.options.max_turns = turns;
    }

    pub fn with_reasoning_effort(&mut self, effort: Option<&str>) {
        self.apply_reasoning_effort(effort);
    }

    pub fn with_time_budget(&mut self, seconds: Option<u64>) {
        self.host.options.time_budget = seconds.map(|seconds| {
            (
                std::time::Instant::now(),
                std::time::Duration::from_secs(seconds),
            )
        });
    }

    pub fn with_required_artifacts(&mut self, paths: Vec<std::path::PathBuf>) {
        self.host.options.require_artifacts = paths;
    }

    pub const fn with_verify_on_finish(&mut self, verify: bool) {
        self.host.options.verify_on_finish = verify;
    }

    /// Opt in to treating a hedged deliverable as unfinished (--require-values).
    pub const fn with_require_values(&mut self, require: bool) {
        self.host.options.require_values = require;
    }

    pub const fn with_verbose_tool_input(&mut self, verbose: bool) {
        self.host.options.verbose_tool_input = verbose;
    }

    /// The required deliverables that exist but answer with a placeholder.
    ///
    /// Reported in the same shape as [`missing_required_artifacts`](Self::missing_required_artifacts)
    /// so one nudge can name both kinds of gap, and empty unless `--require-values`
    /// asked for the check.
    pub fn hedged_required_artifacts(&self) -> Vec<String> {
        if !self.host.options.require_values {
            return Vec::new();
        }
        codape_session::artifacts::hedged_values(&self.host.options.require_artifacts)
            .into_iter()
            .map(|hit| {
                format!(
                    "{} ({} reads {:?})",
                    hit.path.display(),
                    hit.location,
                    hit.value
                )
            })
            .collect()
    }

    /// Every required deliverable that is not yet an answer: absent, empty, or
    /// hedged. The headless checkpoints ask this one question, so the two categories
    /// cannot drift apart into two guards with two rules.
    pub fn unfinished_required_artifacts(&self) -> (Vec<String>, Vec<String>) {
        (
            self.missing_required_artifacts(),
            self.hedged_required_artifacts(),
        )
    }

    pub fn missing_required_artifacts(&self) -> Vec<String> {
        let mut missing = Vec::new();
        for path in &self.host.options.require_artifacts {
            match std::fs::metadata(path) {
                Ok(meta) if meta.is_dir() => {
                    let empty =
                        std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none());
                    if empty {
                        missing.push(format!("{} (directory is empty)", path.display()));
                    }
                }
                Ok(meta) if meta.len() == 0 => {
                    missing.push(format!("{} (file is empty)", path.display()));
                }
                Ok(_) => {}
                Err(_) => missing.push(format!("{} (does not exist)", path.display())),
            }
        }
        missing
    }

    pub fn with_fallback_model(&mut self, fallback: Option<ModelId>) {
        self.host.model.fallback_model.clone_from(&fallback);
        if let Some(ref mut engine) = self.host.session.engine {
            engine.set_fallback_model(fallback);
        }
    }

    #[cfg(test)]
    pub(crate) const fn fallback_model(&self) -> Option<&ModelId> {
        self.host.model.fallback_model.as_ref()
    }

    pub const fn with_replay_user_messages(&mut self, replay: bool) {
        self.host.options.replay_user_messages = replay;
    }

    pub const fn with_include_partial_messages(&mut self, include: bool) {
        self.host.options.include_partial_messages = include;
    }

    pub fn with_telemetry_handle(&mut self, handle: Option<codape_telemetry::TelemetryHandle>) {
        self.host.telemetry = handle;
    }

    pub fn with_plugin_agents(&mut self, agents: Vec<(String, serde_json::Value)>) {
        self.host.plugins.agents = agents;
    }

    pub fn with_plugin_components(
        &mut self,
        themes: Vec<(String, serde_json::Value)>,
        output_styles: Vec<(String, serde_json::Value)>,
        workflows: std::collections::HashMap<String, String>,
        monitors: Option<serde_json::Value>,
        lsp_servers: Vec<(String, serde_json::Value)>,
        other: Vec<(String, Vec<String>)>,
    ) {
        self.host.plugins.themes = themes;
        self.host.plugins.output_styles = output_styles;
        if let Some(map) = self.host.plugins.workflows.as_ref() {
            let mut map = map
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (name, script) in workflows {
                map.insert(name, script);
            }
        }
        self.host.plugins.monitors = monitors;
        // The first configured server becomes the LSP tool's default. The
        // reference shape is `{command, args?, root_uri?}`; an `.lsp.json`
        // path was already read into this map by the plugin crate.
        let first_server = lsp_servers.iter().find_map(|(_, config)| {
            let command = config.get("command")?.as_str()?.to_string();
            let args = config
                .get("args")
                .and_then(serde_json::Value::as_array)
                .map(|args| {
                    args.iter()
                        .filter_map(|arg| arg.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let root_uri = config
                .get("root_uri")
                .or_else(|| config.get("rootUri"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            Some(PluginLspDefaults {
                command,
                args,
                root_uri,
            })
        });
        if first_server.is_some() {
            *self
                .host
                .plugins
                .lsp_defaults
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = first_server;
        }
        self.host.plugins.lsp_servers = lsp_servers;
        self.host.plugins.other_components = other;
    }

    pub fn with_startup_preferences(
        &mut self,
        vim_mode: Option<bool>,
        statusline_theme: Option<String>,
        statusline_format: Option<String>,
    ) {
        self.ui.settings_vim_mode = vim_mode;
        self.ui.settings_statusline_theme = statusline_theme;
        self.ui.settings_statusline_format = statusline_format;
    }

    pub fn with_startup_output_style(&mut self, style_name: Option<String>) {
        let Some(name) = style_name else {
            return;
        };
        if let Some(prompt) = self.output_style_prompt(&name) {
            self.host.session.effects.output_style_text = Some(prompt);
        }
    }

    pub fn with_system_note(&mut self, note: String) {
        self.host.session.effects.system_note =
            Some(match self.host.session.effects.system_note.take() {
                Some(existing) => format!("{existing}\n\n{note}"),
                None => note,
            });
    }

    pub fn output_style_prompt(&self, name: &str) -> Option<String> {
        if let Some((_, value)) = self
            .host
            .plugins
            .output_styles
            .iter()
            .find(|(style, _)| style == name)
        {
            return value.as_str().map(str::to_string).or_else(|| {
                for key in ["prompt", "content", "text"] {
                    if let Some(text) = value.get(key).and_then(serde_json::Value::as_str) {
                        return Some(text.to_string());
                    }
                }
                None
            });
        }
        crate::output_styles::built_in(name).map(|style| style.prompt.to_string())
    }

    pub fn with_provider_label(&mut self, label: String) {
        self.ui.provider_label = label;
    }

    pub fn with_betas(&mut self, betas: Vec<String>) {
        self.host.options.betas = betas;
    }

    pub fn with_system_prompt(&mut self, prompt: Option<String>) {
        self.host.session.effects.override_system_prompt = prompt;
    }

    pub fn with_append_system_prompt(&mut self, prompt: Option<String>) {
        self.host.session.effects.append_system_prompt = prompt;
    }

    #[cfg(test)]
    pub(crate) fn system_prompt_effects_for_test(&self) -> (Option<&str>, Option<String>) {
        (
            self.host.session.effects.override_system_prompt.as_deref(),
            self.host.composed_append_prompt(),
        )
    }

    pub fn with_pr_context(&mut self, context: Option<String>) {
        self.host.options.pr_context = context;
    }

    pub fn with_pending_images(&mut self, images: Vec<codape_core::types::ImageBlock>) {
        self.host.session.effects.pending_images.extend(images);
    }

    #[must_use]
    pub const fn feature_flags(&self) -> &codape_config::flags::FeatureFlags {
        &self.host.options.feature_flags
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn command_context_for_test(&self) -> codape_commands::CommandContext {
        self.build_context()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn hook_layers_for_test(
        &self,
    ) -> Option<&codape_config::settings::HookLayers> {
        self.host.hooks.layers.as_ref()
    }

    #[must_use]
    pub const fn capabilities(&self) -> codape_config::flags::CapabilitySet {
        self.host.options.capabilities
    }

    pub const fn with_chrome_enabled(&mut self, enabled: bool) {
        self.host.options.chrome_enabled = enabled;
    }

    pub fn with_agent(&mut self, agent: Option<String>) {
        self.host.options.agent = agent;
    }

    pub const fn with_explicit_model_override(&mut self, explicit: bool) {
        self.host.model.explicit_model_override = explicit;
    }

    pub const fn with_worktree(&mut self, worktree: bool) {
        self.host.options.worktree = worktree;
    }

    pub fn with_fork_session(&mut self, fork: Option<String>) {
        self.host.options.fork_session = fork;
    }

    pub fn with_resume_session(&mut self, session_id: Option<String>) {
        self.host.options.resume_session = session_id;
    }

    pub fn with_from_pr(&mut self, from_pr: Option<String>) {
        self.host.options.from_pr = from_pr;
    }

    pub fn with_session_name(&mut self, name: Option<String>) {
        self.host.options.session_name = name;
    }

    pub fn with_add_dir(&mut self, dirs: Vec<String>) {
        self.host.options.add_dir = dirs;
    }

    pub fn with_input_format(&mut self, format: String) {
        self.host.options.input_format = format;
    }

    pub const fn with_tmux_enabled(&mut self, tmux: bool) {
        self.host.options.tmux_enabled = tmux;
    }

    pub fn with_debug_file(&mut self, path: Option<std::path::PathBuf>) {
        self.host.options.debug_file = path;
    }

    pub fn with_allowed_tools(&mut self, tools: Vec<String>) {
        self.host.session.effects.allowed_tools_override = Some(tools);
    }

    pub fn apply_cli_config(&mut self) {
        // Persisted startup preferences come from settings, not from a flag.
        if let Some(vim_mode) = self.ui.settings_vim_mode {
            self.ui.vim_mode_enabled = vim_mode;
        }
        if let Some(ref theme) = self.ui.settings_statusline_theme {
            self.ui.current_theme = theme.clone();
        }
        self.reload_keybindings();

        // 0. Named custom agent. The orchestrator rejects unknown names before
        // the loop starts; applying the definition here makes the selection
        // affect the session prompt and tool whitelist rather than being
        // recorded and ignored. Explicit flags win: they are more specific
        // than the agent file.
        self.apply_agent_selection();
        // A definition's `max_tokens` wins, so this runs after the selection:
        // otherwise the environment would silently override a file the person
        // wrote for this session.
        self.apply_output_ceiling();
        self.apply_plugin_agents();

        // 1. Permission mode
        if self.host.permissions.skip {
            if let Some(ref mut engine) = self.host.session.engine {
                let checker = engine.permission_checker();
                let mut c = checker.lock().unwrap();
                c.set_mode(PermissionMode::BypassPermissions);
            }
        } else if let Some(mode) = self.host.permissions.mode
            && let Some(ref mut engine) = self.host.session.engine
        {
            let checker = engine.permission_checker();
            let mut c = checker.lock().unwrap();
            c.set_mode(mode);
        }

        // 1b. Settings-defined permission rules. Installed once, after the
        // mode, so a later `apply_cli_config` call does not duplicate them.
        if !self.host.permissions.rules_installed {
            let rules = self.host.permissions.rules.clone();
            if let (Some(rules), Some(engine)) = (rules, self.host.session.engine.as_ref()) {
                let checker = engine.permission_checker();
                let mut guard = checker.lock().unwrap();
                match codape_config::permission_rules::install_settings_rules(
                    &mut guard,
                    Some(&rules),
                    std::path::Path::new(&self.host.cwd),
                    None,
                ) {
                    Ok(count) => tracing::debug!("installed {count} permission rule(s)"),
                    Err(error) => {
                        tracing::warn!(%error, "permission rules were not installed");
                    }
                }
            }
            self.host.permissions.rules_installed = true;
        }

        // 2. Disable slash commands
        if self.host.options.no_slash_commands {
            self.host.commands.clear();
        }

        // 2b. Disable session persistence — clear memory stores so nothing writes to disk
        if self.host.options.no_persistence {
            self.host.memory.session_store = None;
            self.host.memory.long_term = None;
            self.host.memory.auto_dream = None;
            self.host.memory.team_sync = None;
            // The memory tools hold their own handle to the stores, so
            // dropping the fields above does not stop them writing.
            self.host
                .memory
                .writable
                .store(false, std::sync::atomic::Ordering::Relaxed);
            if let Some(ref mut engine) = self.host.session.engine {
                engine.clear_transcript_path();
            }
            tracing::info!("Session persistence disabled — memory stores cleared");
        } else if let Some(ref mut engine) = self.host.session.engine {
            // Compaction backs the transcript up before overwriting it, but
            // only when it knows where transcripts live. The CLI persists them
            // here; without this the engine's backup path stayed `None` and
            // the pre-compaction backup never ran.
            engine.set_transcript_path(codape_session::session_resume::transcript_dir(
                &self.host.cwd,
            ));
        }

        // 3. Chrome integration. The dispatcher is behind an Arc with clones
        // (the engine and the agent manager), so `Arc::get_mut` never succeeds;
        // the flag is shared instead and both listing and execution honour it.
        if let Some(ref dispatcher) = self.host.agents.dispatcher {
            dispatcher.set_chrome_enabled(self.host.options.chrome_enabled);
        }

        // 4. Session name / title
        if let Some(ref name) = self.host.options.session_name
            && let Some(ref mut engine) = self.host.session.engine
        {
            let mut session = engine.session().clone();
            session.title = Some(name.clone());
            engine.set_session(session);
        }

        // 5. Worktree mode
        //
        // This used to record the *current* directory as the active worktree,
        // with the current branch — so `--worktree` told the session it was
        // isolated while it went on working in the person's own checkout. It
        // creates one now, and the session is pointed at it. A failure is
        // reported rather than papered over: silently working in the checkout
        // is the thing the flag exists to prevent.
        if self.host.options.worktree {
            let previous = std::path::PathBuf::from(&self.host.cwd);
            self.enter_worktree_mode();
            // The hooks are installed later in this function; `set_cwd` fired
            // `CwdChanged` when there was no executor to receive it. Remember
            // the move so the install step can replay it.
            if self.host.cwd != previous.to_string_lossy() {
                self.ui.worktree_previous_cwd = Some(previous);
            }
        }

        // 6. Resume or fork an existing transcript into the current engine session
        if let Some(session_id) = self.host.options.resume_session.clone() {
            if let Err(err) = self.load_session_state(&session_id, true) {
                tracing::warn!("Failed to restore resumed session {session_id}: {err}");
            }
        } else if let Some(fork_id) = self.host.options.fork_session.clone()
            && let Err(err) = self.load_session_state(&fork_id, false)
        {
            tracing::warn!("Failed to load fork session {fork_id}: {err}");
        }

        // 7. Replay user messages from most recent session
        if self.host.options.replay_user_messages
            && let Some(ref mut engine) = self.host.session.engine
            && let Some(session_id) =
                codape_session::session_resume::latest_session_id(&self.host.cwd)
            && let Ok(msgs) =
                codape_session::session_resume::load_resume_messages(&self.host.cwd, &session_id)
        {
            let user_msgs: Vec<_> = msgs
                .into_iter()
                .filter(|m| matches!(m.role, codape_core::types::Role::User))
                .collect();
            let mut session = engine.session().clone();
            session.messages.extend(user_msgs);
            engine.set_session(session);
        }

        // 8. `--add-dir`: grant access, and show the model what is there.
        //
        // The listing alone used to be the whole effect, which told the model
        // a directory existed and then refused the first edit inside it. The
        // dispatcher now folds these roots into every sandbox policy it
        // builds, so the grant and the listing agree.
        if !self.host.options.add_dir.is_empty() {
            let roots: Vec<std::path::PathBuf> = self
                .host
                .options
                .add_dir
                .iter()
                .map(std::path::PathBuf::from)
                .collect();
            // The list is shared rather than copied so a dispatcher built
            // later — this session's own, or a sub-agent's — is granted the
            // same roots without having to be told again. Resolving through
            // the same helper keeps the recorded list and the dispatcher's
            // identical.
            codape_tools::set_shared_sandbox_roots(&self.host.extra_sandbox_roots, roots);
        }
        for dir in &self.host.options.add_dir {
            let path = std::path::Path::new(dir);
            if path.exists() && path.is_dir() {
                let listing = Self::list_directory_contents(path);
                self.host
                    .session
                    .effects
                    .extra_context
                    .push(format!("Directory listing for {dir}:\n{listing}"));
            }
        }

        // The read gate shares the dispatcher's roots: reads stay inside the
        // working directory (after any worktree move) plus `--add-dir`.
        // Without this the read tools auto-allowed anything on the machine,
        // which is the first half of the prompt-injection exfiltration chain.
        if let Some(ref mut engine) = self.host.session.engine {
            let checker = engine.permission_checker();
            let mut c = checker.lock().unwrap();
            let mut roots = vec![std::path::PathBuf::from(&self.host.cwd)];
            roots.extend(
                self.host
                    .options
                    .add_dir
                    .iter()
                    .map(std::path::PathBuf::from),
            );
            c.set_read_roots(roots);
        }

        // 9. Beta feature flags. `--betas` is a real overlay on the
        // environment-provided flags: it resolves into this session's
        // `FeatureFlags` and `CapabilitySet`. A typo is a startup failure, not
        // a warning, because silently dropping a mistyped name looks identical
        // to the flag not existing.
        if !self.host.options.betas.is_empty() {
            let raw = self.host.options.betas.join(",");
            let mut flags = codape_config::flags::FeatureFlags::from_env();
            match flags.apply_comma_list(&raw) {
                Ok(()) => {
                    self.host.options.feature_flags = flags;
                    self.host.options.capabilities = self.host.options.feature_flags.capabilities();
                    tracing::info!(
                        capabilities = ?self.host.options.capabilities,
                        "--betas applied to the session capability set"
                    );
                }
                Err(error) => {
                    let message = format!("--betas: {error}");
                    eprintln!("{message}");
                    self.host.setup_error = Some(message);
                    self.host.running = false;
                }
            }
        }

        // 9. Inert flags. These names are accepted for configuration
        // compatibility but nothing in this build reads them; saying so once
        // at startup is better than letting `--betas` imply an effect it does
        // not have.
        for flag in self.host.options.feature_flags.inert_flags() {
            tracing::warn!(
                flag,
                "feature flag is accepted for compatibility but has no effect in this build"
            );
            // Tracing defaults to `off`, so a user who just passed an inert
            // flag would otherwise see nothing at all.
            eprintln!(
                "warning: feature flag '{flag}' is accepted for compatibility but has no effect in this build"
            );
        }

        // 9a. The dispatcher and the Workflow tool were built before `--betas`
        // was resolved. Both bits are shared, so the session's final flag set
        // still decides whether the tools are offered and callable.
        self.host.workflow_enabled.store(
            self.host.options.feature_flags.workflow_scripts,
            std::sync::atomic::Ordering::Relaxed,
        );
        if let Some(dispatcher) = &self.host.agents.dispatcher {
            dispatcher.set_feature_flags(self.host.options.feature_flags.clone());
            // Whether the provider takes over web search depends on more than
            // the flag — the endpoint has to be able to run a server tool — so
            // the dispatcher is told what the engine will actually send.
            // Retiring the local pair for a declaration that never goes out
            // would leave the session with no search at all.
            let declares = self
                .host
                .session
                .engine
                .as_ref()
                .is_some_and(codape_core::QueryEngine::declares_server_tools);
            dispatcher.set_provider_web_tools(declares);
        }

        // 9b. Context-window overrides. The engine already honors the
        // environment, client-data file and built-in table; settings and
        // experiment values are only reachable here, where both are resolved.
        if let Some(ref mut engine) = self.host.session.engine {
            let resolver = codape_core::types::ContextWindowResolver::from_env_and_client_data()
                .with_settings(self.host.options.context_window_settings.clone())
                .with_experiment(self.host.options.feature_flags.experiment_context_windows());
            engine.set_context_window_resolver(resolver);
            // A window the provider states should be waiting for the next
            // session instead of being learned by a rejection every time.
            // Off in a unit-test build: those run against whatever config home
            // the developer happens to have, and a test must not edit it.
            engine.set_persist_learned_context_window(!cfg!(test));
        }

        // 9c. Engine flag behaviours. `coordinator_mode` and `history_snip`
        // are engine behaviours the engine exposes setters for; the session's
        // flag set is only final here, after `--betas` has been applied.
        if let Some(ref mut engine) = self.host.session.engine {
            let memory_base = std::path::PathBuf::from(&self.host.cwd)
                .join(".codape")
                .join("memory");
            apply_engine_flag_behaviours(
                engine,
                &self.host.options.feature_flags,
                Some(&memory_base),
            );
        }

        // 9d. Auto-dream. The manager is built at construction, before `--betas`
        // is resolved, so the flag is applied here. With `auto_dream` off there
        // is no dream manager and `/auto-dream` reports as much instead of
        // starting a background consolidation the user did not ask for.
        if !self.host.options.feature_flags.auto_dream {
            self.host.memory.auto_dream = None;
        }

        // 10. Pull-request context. The orchestrator fetches this before the
        // REPL exists; the fallback here keeps a direct `with_from_pr` caller
        // honest, and a fetch failure stops startup rather than continuing
        // without the context the flag promised.
        if self.host.options.pr_context.is_none()
            && let Some(ref url) = self.host.options.from_pr
        {
            match crate::from_pr::fetch(url) {
                Ok(context) => self.host.options.pr_context = Some(context.block),
                Err(error) => {
                    let message = format!("--from-pr: {error:#}");
                    eprintln!("{message}");
                    self.host.setup_error = Some(message);
                    self.host.running = false;
                }
            }
        }
        if let Some(ref context) = self.host.options.pr_context {
            self.host
                .session
                .effects
                .extra_context
                .push(context.clone());
        }

        if self.host.options.tmux_enabled {
            tracing::debug!("tmux session/title was applied before startup");
        }

        // 12. Every flag with a product path has been applied above (workflow,
        // dispatcher, auto-dream, and the dispatcher's own tool gates). The
        // compatibility-only names were already warned about in step 9; there
        // is nothing else to install here.

        // 14. Debug file — log that it would be configured
        if let Some(ref debug_path) = self.host.options.debug_file {
            tracing::info!("Debug output file configured: {debug_path:?}");
        }

        // 15. Lifecycle hooks
        //
        // The hooks crate was complete and never installed: the engine kept the
        // no-op executor it is built with, so a `hooks` block in settings.json
        // was parsed, validated, and then did nothing whatsoever. This is the
        // call that makes a configured event actually fire.
        //
        // Hooks from user/project settings come from a source a repository can
        // write, so they are loaded in the `Core` tier. Managed hooks come from
        // an administrator-controlled carrier and are loaded separately as
        // `Managed`, ahead of every core hook regardless of priority. The two
        // documents are never combined first: doing that would either demote
        // the managed hooks or run them twice.
        //
        // `self.host.hooks.layers` is the resolved split. `self.host.hooks.settings`
        // alone is the compatibility path for a hand-built `Settings` (and for
        // callers of `with_hooks`), where the merged value is treated as core.
        let mut hook_sources: Vec<(codape_hooks::HookTier, serde_json::Value)> = Vec::new();
        if let Some(layers) = self.host.hooks.layers.as_ref() {
            if let Some(value) = &layers.managed {
                hook_sources.push((codape_hooks::HookTier::Managed, value.clone()));
            }
            if let Some(value) = &layers.plugin {
                hook_sources.push((codape_hooks::HookTier::Plugin, value.clone()));
            }
            if let Some(value) = &layers.core {
                hook_sources.push((codape_hooks::HookTier::Core, value.clone()));
            }
        } else if let Some(hooks) = &self.host.hooks.settings {
            hook_sources.push((codape_hooks::HookTier::Core, hooks.clone()));
        }

        // 15a. `agent_triggers` gates the agent-kind hook path. An `agent` hook
        // is an agentic verifier the session runs with its own model, which is
        // exactly the "agent trigger" the flag names. With the flag off those
        // entries are dropped before the registry sees them, so a configured
        // agent hook cannot run; the other four kinds are untouched. Saying so
        // out loud keeps a silently-dropped hook from looking like one that ran.
        let mut skipped_agent_hooks = 0;
        if !self.host.options.feature_flags.agent_triggers {
            for (_, value) in &mut hook_sources {
                let (filtered, skipped) = strip_agent_hooks(value);
                *value = filtered;
                skipped_agent_hooks += skipped;
            }
        }
        if skipped_agent_hooks > 0 {
            tracing::warn!(
                count = skipped_agent_hooks,
                "agent hooks skipped: the 'agent_triggers' feature flag is off"
            );
            eprintln!(
                "warning: skipped {skipped_agent_hooks} agent hook(s): the 'agent_triggers' \
                 feature flag is off (enable it with --betas agent_triggers)"
            );
        }

        let mut installed_hook_count = 0;
        // Mods are hooks too: a session with `CODAPE_MODS` but no settings
        // hooks must still build the registry and attach the JS executor.
        if !hook_sources.is_empty() || codape_mods::is_enabled() {
            let hook_count: usize = hook_sources
                .iter()
                .map(|(_, value)| count_configured_hooks(value))
                .sum();
            if let Some(ref mut engine) = self.host.session.engine {
                match codape_hooks::HookRegistry::from_settings_sources(
                    hook_sources.iter().map(|(tier, value)| (*tier, value)),
                ) {
                    Ok(registry) => {
                        // What `/hooks` lists. Captured here because the
                        // executor is a trait object from the next line on and
                        // cannot be asked for its contents.
                        self.host.hook_details = registry
                            .configured()
                            .into_iter()
                            .map(|hook| {
                                format!(
                                    "{:?} {} ({}): {}",
                                    hook.tier,
                                    hook.event,
                                    format!("{:?}", hook.kind).to_lowercase(),
                                    hook.label()
                                )
                            })
                            .collect();
                        // Three kinds — `prompt`, `agent`, `mcp_tool` — need a
                        // model client and the tool registry, which the hooks
                        // crate cannot reach. Without this they load and then
                        // fail, which denies on a gating event.
                        let mut registry = registry;
                        if let (Some(api), Some(dispatcher)) = (
                            self.host.session.api_client.as_ref(),
                            self.host.agents.dispatcher.as_ref(),
                        ) {
                            registry.set_action_runner(Arc::new(
                                codape_session::hook_actions::SessionHookActionRunner::new(
                                    api.clone_box(),
                                    Arc::clone(dispatcher)
                                        as Arc<dyn codape_session::hook_actions::HookToolCaller>,
                                    self.host.model.current.clone(),
                                ),
                            ));
                        }
                        // A `command` hook running with `stream: true` can
                        // ask the session a question. Without a handler every
                        // request was answered `-32601`; this one answers the
                        // read-only session facts and refuses the rest.
                        let session_cwd = engine.session().cwd.clone();
                        let session_id = engine.session().session_id.to_string();
                        let session_model = engine.model().clone();
                        // Captured before the two values move into the request
                        // handler: a mod's read-only `$` sees these facts.
                        let permission_mode = engine.permission_checker().lock().map_or_else(
                            |poisoned| poisoned.into_inner().mode(),
                            |checker| checker.mode(),
                        );
                        // The surface the session is presented in. Codape
                        // ships the terminal; registering it here is what
                        // makes its id and capabilities reach mods through
                        // `e.surface` / `e.surfaceCapabilities`.
                        let mut surfaces = codape_core::surface::SurfaceRegistry::new();
                        // An interactive loop is the terminal: it draws, it has a
                        // pointer, and a `--surface` claim would only mislead. A
                        // headless run draws nothing, so it reports the identity the
                        // host declared with the capabilities the channel actually
                        // has — mods branch on `e.surface` and `mouse`, and telling
                        // them a terminal was clicking buttons nothing could click
                        // was the old lie.
                        let surface: Arc<dyn codape_core::surface::UiSurface + Send + Sync> =
                            if self.interactive {
                                if self.surface_claim.is_some() {
                                    tracing::debug!(
                                        "--surface is for headless runs; the interactive loop is the terminal"
                                    );
                                }
                                Arc::new(codape_ui::surface::TerminalSurface::new())
                            } else {
                                Arc::new(codape_ui::surface::TextSurface::new(
                                    Self::headless_surface(
                                        self.surface_claim.as_deref(),
                                        self.press_channel,
                                    ),
                                ))
                            };
                        if let Err(error) = surfaces.register(surface) {
                            tracing::warn!(%error, "could not register the session surface");
                        }
                        let mod_session = codape_mods::ModSession {
                            cwd: session_cwd.to_string_lossy().to_string(),
                            model: session_model.0.clone(),
                            permission_mode: format!("{permission_mode:?}"),
                            surface: surfaces
                                .active_descriptor()
                                .unwrap_or_else(codape_core::surface::SurfaceDescriptor::terminal),
                        };
                        registry.set_request_handler(Arc::new(
                            codape_session::hook_actions::SessionHookRequestHandler::new(
                                session_cwd,
                                session_id,
                                session_model,
                                engine.permission_checker(),
                            ),
                        ));
                        // In-process JavaScript mods (opt-in via `CODAPE_MODS`
                        // or `CODAPE_MODS_DIR`): their hooks run first, then
                        // the hooks from settings.
                        let inner = registry.into_executor();
                        let hooks: Arc<dyn codape_core::hook_executor::HookExecutor + Send + Sync> =
                            match codape_mods::JsHookExecutor::load_from_env(
                                mod_session,
                                Some(Arc::clone(&inner)
                                    as Arc<
                                        dyn codape_core::hook_executor::HookExecutor + Send + Sync,
                                    >),
                            ) {
                                Some(Ok(executor)) => {
                                    // One startup line. The hashes come from
                                    // the load report and are informational:
                                    // there is no signature or trust store.
                                    let line = mods_startup_line(
                                        executor.load_report(),
                                        executor.runtime().dir(),
                                    );
                                    tracing::info!("{line}");
                                    eprintln!("{line}");
                                    self.mod_ui.ui_handle = Some(executor.ui_handle());
                                    self.host.mods.submit_queue = executor.submit_queue();
                                    Arc::new(executor)
                                }
                                Some(Err(error)) => {
                                    tracing::warn!("mods were not loaded: {error}");
                                    inner
                                }
                                None => inner,
                            };
                        engine.set_hooks(Arc::clone(&hooks));
                        // The hooks fired from inside a tool (`WorktreeCreate`,
                        // `TaskCompleted`) and from a sub-agent (`SubagentStart`,
                        // `SubagentStop`, `TeammateIdle`) cannot reach the
                        // engine's executor: the tool dispatcher and the agent
                        // manager each hold their own reference. Installing the
                        // same executor on all three is what makes a configured
                        // hook on those events run at all.
                        // Trait upcasting drops the auto-trait bounds the
                        // engine's setter names; the executor is still one
                        // allocation.
                        let plain: Arc<dyn codape_core::hook_executor::HookExecutor> =
                            Arc::clone(&hooks) as _;
                        if let Some(ref dispatcher) = self.host.agents.dispatcher {
                            dispatcher.set_hooks(Arc::clone(&plain));
                            // `--worktree` moved the session before this point,
                            // when no executor existed to hear `CwdChanged`.
                            // Replay that one move now.
                            if let Some(previous) = self.ui.worktree_previous_cwd.take() {
                                dispatcher.refire_cwd_changed(previous);
                            }
                        }
                        if let Some(ref manager) = self.host.agents.manager {
                            if let Ok(mut manager) = manager.try_lock() {
                                manager.set_hooks(Arc::clone(&plain));
                            } else {
                                tracing::warn!(
                                    "the sub-agent manager was busy; sub-agent hooks are not installed"
                                );
                            }
                        }
                        installed_hook_count = hook_count;
                    }
                    Err(e) => tracing::warn!("hooks in settings were not loaded: {e}"),
                }
            }
        }
        self.host.hooks.active = installed_hook_count;
    }

    pub fn reload_keybindings(&mut self) {
        let home_file = codape_config::config_home().join("keybindings.json");
        let project_file = std::path::Path::new(&self.host.cwd).join(".codape/keybindings.json");
        let loaded = codape_ui::keybindings::KeyBindings::load(&[&home_file, &project_file]);
        for note in &loaded.notes {
            // Validation problems are warnings to the person who wrote the
            // file, not reasons to start without keys.
            tracing::warn!(note, "keybindings.json");
        }
        self.ui.keybinding_notes = loaded.notes;
        self.ui.keybinding_sources = loaded.sources;
        self.ui.keybindings = loaded.bindings;
    }

    pub fn apply_plugin_agents(&self) {
        if self.host.plugins.agents.is_empty() {
            return;
        }
        let Some(manager) = self.host.agents.manager.as_ref() else {
            return;
        };
        for (name, value) in &self.host.plugins.agents {
            let mut value = value.clone();
            if value
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_none()
                && let Some(object) = value.as_object_mut()
            {
                object.insert("name".to_string(), serde_json::Value::String(name.clone()));
            }
            match serde_json::from_value::<codape_agents::CustomAgentDef>(value) {
                Ok(definition) => {
                    if let Ok(mut manager) = manager.try_lock() {
                        manager.register_custom_agent(definition);
                    } else {
                        tracing::warn!(
                            agent = %name,
                            "plugin agent definition skipped: the agent manager is busy"
                        );
                    }
                }
                Err(error) => tracing::warn!(
                    agent = %name,
                    %error,
                    "plugin agent definition is not a valid custom agent"
                ),
            }
        }
    }

    pub fn apply_agent_selection(&mut self) {
        let Some(name) = self.host.options.agent.clone() else {
            return;
        };
        match crate::agent_selection::resolve_agent_at(&name, std::path::Path::new(&self.host.cwd))
        {
            Ok(agent) => self.apply_resolved_agent(agent),
            Err(error) => tracing::warn!("--agent was not applied: {error}"),
        }
    }

    pub fn apply_resolved_agent(&mut self, agent: crate::agent_selection::ResolvedAgent) {
        if self.host.session.effects.override_system_prompt.is_none() {
            self.host.session.effects.override_system_prompt = Some(agent.system_prompt);
        }
        if self.host.session.effects.allowed_tools_override.is_none()
            && !agent.allowed_tools.is_empty()
        {
            self.host.session.effects.allowed_tools_override = Some(agent.allowed_tools);
        }

        // Resource defaults from the definition apply unless the person chose
        // otherwise on the command line. `--model` is the only CLI override;
        // the definition's limit beats both the engine default and
        // `CODAPE_MAX_TOKENS`, so the flag recorded here protects it from
        // [`Self::apply_output_ceiling`].
        if !self.host.model.explicit_model_override
            && let Some(model) = agent.model
        {
            self.host.model.current = ModelId(model);
        }
        if let Some(max_tokens) = agent.max_tokens.filter(|limit| *limit > 0) {
            self.host.model.max_tokens = max_tokens;
            self.host.model.max_tokens_from_agent = true;
        }
        if let Some(ref mut engine) = self.host.session.engine {
            engine.set_model(self.host.model.current.clone());
            engine.set_max_tokens(self.host.model.max_tokens);
        }
    }

    pub fn set_model(&mut self, model: ModelId) {
        self.host.model.current = model.clone();
        if let Some(ref mut engine) = self.host.session.engine {
            engine.set_model(model);
        }
        // Sub-agents inherit the session model when their definition names
        // none, so a switch has to reach the manager too. This is best-effort:
        // a manager locked by a spawn in flight keeps the model it had, and the
        // next switch reaches it.
        if let Some(manager) = self.host.agents.manager.as_ref()
            && let Ok(mut manager) = manager.try_lock()
        {
            manager.set_model(self.host.model.current.clone());
        }
    }
}
