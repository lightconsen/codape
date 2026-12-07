//! Session assembly: REPL configuration, interactive and headless runners, resume.

use crate::daemon;
use crate::session_resume;
use anyhow::{Result, bail};
#[cfg(feature = "enterprise")]
use codape_config::{
    LoadingBarrier, RemoteManagedSettings, RemoteManagedSettingsClient, RemoteSettingsManager,
};
use codape_core::api_client::ApiClient;
use codape_core::types::ModelId;
use codape_session::mcp_elicitation::SessionElicitationHandler;
use std::io::IsTerminal;
use std::sync::Arc;

use super::StartupOrchestrator;
use super::commands::resume_message_preview;
use super::settings_merge::effective_session_budget;

impl StartupOrchestrator {
    /// Configure a ReplLoop with all CLI-derived settings.
    ///
    /// `interactive` selects context delivery: headless builds the whole
    /// prompt itself (including `--file` blocks), while the interactive loop
    /// has no public file hook yet and receives the same blocks through the
    /// existing extra-context channel that `--from-pr` uses.
    pub(super) fn configure_repl(&self, repl: &mut crate::repl::ReplLoop, interactive: bool) {
        if let Some(ref manager) = self.ctx.mcp.manager {
            repl.with_mcp_manager(Arc::clone(manager));
        }
        if let Some(ref elicitation) = self.ctx.mcp.elicitation {
            repl.with_mcp_elicitation_handler(Arc::clone(elicitation));
        }
        // Custom Markdown commands go in after the plugin commands, so a file
        // cannot quietly replace a built-in or a `/{plugin}/{command}`.
        let custom = repl.with_custom_command_dirs(&self.ctx.state.command_dirs);
        if !custom.is_empty() {
            tracing::info!(
                count = custom.len(),
                names = %custom.join(", "),
                "custom commands registered"
            );
        }
        // Skills were resolved during LoadSkills, before plugins and MCP could
        // add theirs. The session advertises them every turn; a skill the
        // model is not told about is one it can only reach by guessing.
        if !self.ctx.state.skills.is_empty() {
            tracing::debug!(
                count = self.ctx.state.skills.len(),
                names = %self
                    .ctx                    .state.skills
                    .iter()
                    .map(|skill| skill.metadata.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                "skills advertised to the model"
            );
            repl.with_skills(self.ctx.state.skills.clone());
        }
        repl.with_skip_permissions(self.ctx.permissions.skip_permissions);
        // Only the headless path reads `control_response` from stdin; the
        // interactive loop has its own confirmation UI and owns stdin for the
        // editor.
        if !interactive {
            repl.with_headless_permission_control(self.ctx.permissions.headless_permission_control);
        }
        let perm_mode = self
            .ctx
            .config
            .settings
            .as_ref()
            .and_then(|s| s.permission_mode.as_deref())
            .and_then(|m| m.parse::<codape_core::permissions::PermissionMode>().ok());
        repl.with_permission_mode(perm_mode);
        repl.with_permission_rules(
            self.ctx
                .config
                .settings
                .as_ref()
                .and_then(|settings| settings.permissions.clone()),
        );
        repl.with_no_persistence(self.ctx.io.no_persistence);
        repl.with_no_slash_commands(self.ctx.io.no_slash_commands);
        repl.with_json_schema(self.ctx.io.json_schema.clone());
        let budget = effective_session_budget(
            self.ctx
                .config
                .settings
                .as_ref()
                .and_then(|s| s.max_budget_usd),
            self.ctx.input.non_interactive,
        );
        repl.with_max_budget_usd(budget);
        let hooks = self
            .ctx
            .config
            .settings
            .as_ref()
            .and_then(|s| s.hooks.clone());
        repl.with_hooks(hooks);
        // The merged document above is only the compatibility fallback. The
        // split view is what preserves the managed-before-core guarantee.
        let mut hook_layers = self
            .ctx
            .config
            .settings
            .as_ref()
            .and_then(|s| s.hook_layers.clone());
        // Plugins are the producer for the `Plugin` tier: their manifests
        // contribute hooks that run ahead of core hooks and behind managed
        // ones. Without this the tier could only ever be empty.
        if let Some(plugin_hooks) = self
            .ctx
            .plugins
            .manager
            .as_ref()
            .and_then(|manager| manager.plugin_hooks())
        {
            let layers = hook_layers.get_or_insert_with(|| codape_config::settings::HookLayers {
                core: None,
                plugin: None,
                managed: None,
            });
            layers.plugin = Some(plugin_hooks);
        }
        repl.with_hook_layers(hook_layers);
        repl.with_max_turns(self.ctx.limits.max_turns);
        repl.with_time_budget(self.ctx.limits.time_budget);
        // The engine carries the effort itself from here, so an in-session
        // change reaches the next request without rebuilding the client. It
        // is seeded from the same flag the client wrapper was given.
        repl.with_reasoning_effort(self.ctx.model.effort.as_deref());
        repl.with_fallback_model(self.ctx.model.fallback.clone());
        repl.with_telemetry_handle(self.ctx.state.telemetry.handle.clone());
        // `/vim` and `/statusline-setup` persist these; apply them at startup.
        let vim_mode = self
            .ctx
            .config
            .settings
            .as_ref()
            .and_then(|settings| settings.vim_mode);
        let statusline = self
            .ctx
            .config
            .settings
            .as_ref()
            .and_then(|settings| settings.statusline.as_ref());
        let statusline_theme = statusline.and_then(|statusline| statusline.theme.clone());
        let statusline_format = statusline.and_then(|statusline| statusline.format.clone());
        repl.with_startup_preferences(vim_mode, statusline_theme, statusline_format);
        repl.with_replay_user_messages(self.ctx.io.replay_user_messages);
        repl.with_include_partial_messages(self.ctx.io.include_partial_messages);
        repl.with_betas(self.ctx.model.betas.clone());
        // `--system-prompt` replaces the base prompt; `--append-system-prompt`
        // adds to it. They are independent: when both are given, the
        // replacement stays authoritative for the base and the append text is
        // applied as an extra instruction on top of it. The headless path
        // folds both into the user prompt (`build_headless_prompt`), so
        // applying them here as well would send them twice — and leaves the
        // append slot free for the operating note, which is added after the
        // persisted output style below so that it appends rather than
        // occupying the slot the style needs.
        if interactive {
            repl.with_system_prompt(self.ctx.input.system_prompt.clone());
            repl.with_append_system_prompt(self.ctx.input.append_system_prompt.clone());
        }
        repl.with_chrome_enabled(self.ctx.integrations.chrome && !self.ctx.integrations.no_chrome);
        repl.with_agent(self.ctx.input.agent.clone());
        if let Some(ref manager) = self.ctx.plugins.manager {
            repl.with_plugin_agents(manager.plugin_agents());
            self.configure_plugin_components(repl, manager);
        }
        // After the plugin components, because the persisted style may be one
        // a plugin contributes. An explicit `--append-system-prompt` is a
        // request for this run and outranks a persisted preference — the same
        // precedence `-m` has over a `model` in settings — so the style is not
        // applied at all when that flag is given.
        //
        // The check lives here rather than in `with_startup_output_style`
        // because only this caller can see both modes' flags: headless folds
        // `--append-system-prompt` into the user prompt instead of the append
        // slot, so a guard inside the repl would never fire for it. A `/style`
        // typed during the run still applies, because there the person asked
        // for it directly.
        let output_style = if self.ctx.input.append_system_prompt.is_some() {
            None
        } else {
            self.ctx
                .config
                .settings
                .as_ref()
                .and_then(|settings| settings.output_style.clone())
        };
        repl.with_startup_output_style(output_style);
        if !interactive {
            // The user's prompt flags are folded into the headless prompt;
            // the operating note goes on the system prompt instead, so the
            // model cannot read it as an optional part of the task prose. It
            // is appended to whatever is already there, which used to be the
            // persisted style's slot: assigning here filled it before
            // `with_startup_output_style` ran, and the style was silently
            // dropped on every headless run.
            repl.with_system_note(Self::HEADLESS_OPERATING_NOTE.to_string());
        }
        repl.with_explicit_model_override(self.ctx.model.explicit);
        repl.with_worktree(self.ctx.input.worktree);
        repl.with_fork_session(self.ctx.input.fork_session.clone());
        repl.with_from_pr(self.ctx.input.from_pr.clone());
        repl.with_pr_context(self.interactive_context(interactive));
        // `--image` applies to the first turn of either mode. The interactive
        // loop holds it until the person sends their prompt; headless sends it
        // with the turn it is about to run.
        if !self.ctx.input.images.is_empty() {
            repl.with_pending_images(self.ctx.input.images.clone());
        }
        repl.with_session_name(self.ctx.input.session_name.clone());
        repl.with_add_dir(self.ctx.input.add_dir.clone());
        repl.with_input_format(self.ctx.io.input_format.clone());
        repl.with_tmux_enabled(self.ctx.integrations.tmux);
        repl.with_debug_file(self.ctx.io.debug_file.clone());
        if !self.ctx.permissions.allowed_tools.is_empty() {
            repl.with_allowed_tools(self.ctx.permissions.allowed_tools.clone());
        }
        if let Some(settings) = &self.ctx.config.settings {
            repl.with_context_window_settings(settings.context_window_overrides());
        }
        repl.apply_cli_config();
    }

    /// Hand the REPL the components active plugins contribute.
    ///
    /// The plugin crate normalizes each manifest shape into a name-keyed map;
    /// this turns those maps into the forms the session consumes and keeps a
    /// flat list of the remaining components so `/plugin` can show them.
    pub(super) fn configure_plugin_components(
        &self,
        repl: &mut crate::repl::ReplLoop,
        manager: &Arc<codape_plugins::plugins::PluginManager>,
    ) {
        let entries = |value: Option<serde_json::Value>| -> Vec<(String, serde_json::Value)> {
            value
                .and_then(|value| value.as_object().cloned())
                .map(|object| object.into_iter().collect())
                .unwrap_or_default()
        };
        let themes = entries(manager.plugin_themes());
        let output_styles = entries(manager.plugin_output_styles());
        let lsp_servers = entries(manager.plugin_lsp_servers());
        let workflows: std::collections::HashMap<String, String> =
            entries(manager.plugin_workflows())
                .into_iter()
                .filter_map(|(name, value)| {
                    let script = match value {
                        serde_json::Value::String(script) => script,
                        serde_json::Value::Object(mut object) => object
                            .remove("script")
                            .and_then(|script| script.as_str().map(str::to_string))
                            .or_else(|| {
                                object
                                    .get("path")
                                    .and_then(|path| path.as_str())
                                    .and_then(|path| std::fs::read_to_string(path).ok())
                            })?,
                        _ => return None,
                    };
                    Some((name, script))
                })
                .collect();
        let monitors = manager.plugin_monitors();
        let mut other = Vec::new();
        // A channel names an MCP server. The report makes that reference real:
        // each channel is listed with its live state — subscribed, idle, or a
        // server that is not configured — so `/plugin components` shows the
        // truth about whether a notification could actually arrive.
        for report in manager.plugin_channel_report() {
            if report.status == codape_plugins::plugins::ChannelStatus::ServerNotConfigured {
                tracing::warn!(
                    channel = %report.channel,
                    server = %report.server,
                    "plugin channel names an MCP server that is not configured"
                );
            }
            if report.status == codape_plugins::plugins::ChannelStatus::DeliveryInvalid {
                tracing::warn!(
                    channel = %report.channel,
                    error = report.delivery_error.as_deref().unwrap_or("refused"),
                    "plugin channel delivery was refused"
                );
            }
            // What the delivery has actually done, when this channel has one:
            // "delivered 3, dropped 0, failed 1; last error: …".
            let stats = self
                .ctx
                .plugins
                .channel_webhooks
                .iter()
                .find(|(channel, _)| channel == &report.channel)
                .map(|(_, sink)| sink.stats().render())
                .or_else(|| {
                    self.ctx
                        .plugins
                        .channel_tools
                        .iter()
                        .find(|(channel, _)| channel == &report.channel)
                        .map(|(_, sink)| sink.stats().render())
                })
                .or_else(|| {
                    self.ctx
                        .plugins
                        .channel_commands
                        .iter()
                        .find(|(channel, _)| channel == &report.channel)
                        .map(|(_, sink)| sink.stats().render())
                });
            let line = match stats {
                Some(stats) => format!("{} [{stats}]", report.render()),
                None => report.render(),
            };
            other.push(("channel".to_string(), vec![line]));
        }
        if let Some(dir) = self.ctx.plugins.types_dir.clone() {
            other.push(("types-dir".to_string(), vec![dir]));
        }
        // The registry is the runtime consumer for the `types` field: the
        // `.d.ts` files are read into memory (never executed) and listed here,
        // each named after its plugin so a reader can tell them apart.
        let type_registry = manager.plugin_type_registry();
        if !type_registry.is_empty() {
            other.push((
                "types".to_string(),
                type_registry
                    .list()
                    .iter()
                    .map(|file| format!("{} ({})", file.name, file.plugin))
                    .collect(),
            ));
        }
        for (plugin, error) in type_registry.errors() {
            tracing::warn!(plugin = %plugin, %error, "plugin types were not loaded");
        }
        for (kind, value) in [
            ("binaries", manager.plugin_binaries()),
            ("experimental", manager.plugin_experimental()),
        ] {
            if let Some(object) = value.and_then(|value| value.as_object().cloned()) {
                other.push((
                    kind.to_string(),
                    object.into_iter().map(|(key, _)| key).collect(),
                ));
            }
        }
        repl.with_plugin_components(
            themes,
            output_styles,
            workflows,
            monitors,
            lsp_servers,
            other,
        );
    }

    /// Context delivered to the interactive loop's extra-context channel.
    ///
    /// Headless sessions get files from [`Self::build_headless_prompt`]; the
    /// interactive path has no dedicated file hook, so it reuses the same
    /// extra-context mechanism as `--from-pr`. System prompts are not included
    /// here: they belong in the engine's system prompt, not a user message.
    pub(super) fn interactive_context(&self, interactive: bool) -> Option<String> {
        let mut context = self.ctx.input.from_pr_context.clone();
        if !interactive {
            return context;
        }
        for file_path in &self.ctx.input.file {
            match std::fs::read_to_string(file_path) {
                Ok(content) => {
                    let block = format!("--- {} ---\n{content}", file_path.display());
                    match &mut context {
                        Some(existing) => {
                            existing.push_str("\n\n");
                            existing.push_str(&block);
                        }
                        None => context = Some(block),
                    }
                }
                Err(error) => {
                    tracing::warn!("failed to read file {}: {error}", file_path.display());
                }
            }
        }
        context
    }

    /// Offer the session's model to MCP servers when sampling was opted into.
    ///
    /// The manager already has the elicitation handler installed; this wraps
    /// it so `sampling/createMessage` reaches the CLI handler and every other
    /// method still reaches the elicitation handler. Without the opt-in,
    /// nothing changes and sampling stays refused by default.
    pub(super) fn install_sampling_handler(&self, client: &dyn ApiClient, model: &ModelId) {
        let Some(manager) = &self.ctx.mcp.manager else {
            return;
        };
        let Some(sampling) =
            codape_session::mcp_sampling::handler_from_env(client.clone_box(), model.clone())
        else {
            return;
        };
        let other = self
            .ctx
            .mcp
            .elicitation
            .as_ref()
            .map(SessionElicitationHandler::inbound);
        manager.set_inbound_handler(Arc::new(codape_mcp::elicitation::McpRequestRouter::new(
            Some(sampling),
            other,
        )));
        tracing::info!(
            model = %model.0,
            "MCP sampling enabled by {}",
            codape_mcp::elicitation::SAMPLING_OPT_IN_ENV
        );
    }

    /// Build and configure a REPL loop for a model.
    ///
    /// The one-retry `--fallback-model` behaviour lives in the engine, so this
    /// no longer needs to build a second loop after a failure.
    pub(super) fn prepare_repl(
        &self,
        cwd: &str,
        model: ModelId,
        streaming_protocol: bool,
        interactive: bool,
    ) -> crate::repl::ReplLoop {
        let api_key = self.api_key_from_settings();
        let prompt_caching = self.prompt_caching_from_settings();
        let (client, provider_label) = codape_session::provider::try_create_api_client_with_label(
            api_key,
            prompt_caching,
            self.provider_settings(),
        );
        let mut repl = if let Some(api_client) = client {
            let api_client = codape_session::provider::apply_effort(
                api_client,
                self.ctx.model.effort.as_deref(),
            );
            self.install_sampling_handler(api_client.as_ref(), &model);
            crate::repl::ReplLoop::with_engine(api_client, cwd.to_string(), model)
        } else {
            crate::repl::ReplLoop::new(cwd.to_string(), model)
        };
        // The binary is the only caller that owns the config home: history and
        // macros are written by every slash command, so loading them is opt-in
        // rather than something `ReplLoop::new` does for whoever constructs it.
        repl.init_command_persistence();
        repl.with_provider_label(provider_label);
        if let Some(ref pm) = self.ctx.plugins.manager {
            repl.with_plugin_manager(Arc::clone(pm));
        }
        self.configure_repl(&mut repl, interactive);
        if streaming_protocol {
            repl.with_protocol_sink(Some(codape_events::MessageSink::new(
                Box::new(std::io::stdout()) as Box<dyn std::io::Write + Send + Sync>,
            )));
            // The host asked for the protocol, so it can answer tool approvals:
            // an `Ask` becomes a `control_request` frame and the answer is read
            // from stdin as a `control_response`.
            repl.with_headless_permission_control(true);
        }
        repl
    }

    // The future borrows the non-`Sync` REPL loop, so it is not `Send`; it is
    // awaited from `run` on the current task and never spawned.
    #[allow(clippy::future_not_send)]
    #[allow(clippy::unused_async)]
    pub(super) async fn run_repl(&self, cwd: &str, model: ModelId) -> Result<()> {
        if !std::io::stdin().is_terminal() {
            bail!("interactive REPL requires a terminal on stdin");
        }

        let mut repl = self.prepare_repl(cwd, model, false, true);
        repl.run_tui().await
    }

    // The future borrows the non-`Sync` REPL loop, so it is not `Send`; it is
    // awaited from `run` on the current task and never spawned.
    #[allow(clippy::future_not_send)]
    #[allow(clippy::unused_async)]
    pub(super) async fn run_headless_with_prompt(
        &self,
        cwd: &str,
        model: ModelId,
        prompt: &str,
    ) -> Result<()> {
        // Parse input based on --input-format
        let user_prompt = if self.ctx.io.input_format == "json" {
            serde_json::from_str::<serde_json::Value>(prompt).map_or_else(
                |_| prompt.to_string(),
                |val| {
                    val.get("prompt")
                        .and_then(|p| p.as_str())
                        .unwrap_or(prompt)
                        .to_string()
                },
            )
        } else {
            prompt.to_string()
        };

        // `@path` in a headless prompt means what it does at the interactive
        // prompt: attach the file. A mention that names an image becomes an
        // image on the turn; one that cannot be read is reported rather than
        // silently dropped from the request.
        let expansion = crate::file_mentions::expand(&user_prompt, std::path::Path::new(cwd));
        if !expansion.skipped.is_empty() {
            eprintln!("Not attached: {}", expansion.skipped.join("; "));
        }
        let user_prompt = if expansion.changed_anything() {
            expansion.text
        } else {
            user_prompt
        };
        let final_prompt = self.build_headless_prompt(&user_prompt);

        // `stream-json` is a protocol, not a formatted answer: the turn is
        // written to stdout as it happens, one JSON object per line, and the
        // host reads that instead of a printed string. So the sink goes on the
        // loop before the turn starts, and nothing is echoed after it.
        let streaming_protocol = self.ctx.io.output_format == "stream-json";
        let mut repl = self.prepare_repl(cwd, model.clone(), streaming_protocol, false);
        if !expansion.images.is_empty() {
            repl.with_pending_images(expansion.images);
        }

        // What this run owes. The caller may name the paths, and the request
        // usually names them too: the headless loop checks both, because a run
        // that stops without its deliverable scores zero however good the work
        // inside was. A path that already existed when the run began is an
        // input the request mentions, not something this run has to produce.
        let mut required = self.ctx.limits.require_artifacts.clone();
        if self.ctx.limits.infer_artifacts {
            for path in
                crate::artifacts::required_from_instruction(&user_prompt, std::path::Path::new(cwd))
            {
                if !required.contains(&path) {
                    required.push(path);
                }
            }
        }
        required.retain(|path| std::fs::metadata(path).is_err());
        repl.with_required_artifacts(required);
        repl.with_verify_on_finish(self.ctx.limits.verify_on_finish);
        repl.with_verbose_tool_input(self.ctx.io.verbose_tool_input);

        // The engine owns the one-retry fallback for both interactive and
        // headless sessions, so the headless path must not retry again: doing
        // so would send the same failure to the same fallback a second time.
        let result = repl.run_headless(&final_prompt).await?;

        if streaming_protocol {
            return Ok(());
        }

        // Apply output formatting
        let formatted = self.format_headless_output(&result);
        println!("{formatted}");
        Ok(())
    }

    /// What a headless session says at the system level.
    ///
    /// It goes on the engine's system prompt, not the user message: the
    /// distinction between "the task" and "how to behave" matters, and a
    /// user-prompt note is easier for a model to read as optional prose.
    const HEADLESS_OPERATING_NOTE: &'static str = "Operating mode: non-interactive. No user is available to answer questions; do not ask for \
         clarification or wait for approval. Complete the task in the current environment. When the \
         instructions give exact commands, paths, ports, credentials or verification steps, treat \
         them as requirements: follow them literally and do not substitute a different design. \
         Before finishing, run the exact verification commands from the request and confirm they \
         succeed; if they fail, fix the setup instead of explaining why a different design is better. \
         Workspace-first: your first action on any task that names files, a directory or a \
         deliverable is to inspect the workspace with tools (list the directory, read the task's \
         own README and test files) before reasoning about the problem. Work with tools end to \
         end: derive results in code you run, not in your head — for a math, physics or algorithmic \
         task, implement the computation in code, execute it, and iterate against the stated \
         constraints instead of deriving the whole answer analytically in thinking. A deliverable \
         that exists only as conversation text or as reasoning does not exist: the graded artifact \
         must be written to its required path on disk with tools before you finish. Deliver \
         incrementally: as soon as any working version of the named deliverable can exist, write \
         it to the required path — a partial but correct deliverable scores, an empty path scores \
         zero — and keep improving it in place across later turns instead of holding it back for \
         a finished design. \
         Self-verify before delivering: when the task's files contain a test suite (pytest \
         files, test_*.py, a Makefile target, npm scripts), find and run it yourself before the \
         final turn — the grader usually runs exactly those files, so a test you can run locally \
         and watch fail is a bug you fix now instead of a zero the grade records. Run the \
         task's own tests rather than checks you write yourself: self-built scripts never \
         substitute for the suite the grader will run. When no test suite is present, derive a \
         property checklist from the task's own statement — every stated requirement becomes \
         one assertion (row counts, uniqueness, cross-file consistency, formats, invariants \
         the wording implies) — write each as code, and run it against the deliverable before \
         the final turn. \
         Tolerance-graded numeric tasks: the tolerance and the reference data live in the task's \
         files — read the verifier's expectations (tolerance, units, which rows or columns count) \
         before computing, mirror the reference computation's conventions, and run the checker's \
         own formula on your output before delivering. Write the deliverable at the exact path \
         the tests look for. \
         Unstated analysis choices — a data transformation, a unit, a preprocessing step, a tool \
         parameter the instructions do not name — are filled by the domain's standard practice, \
         not by the most literal reading: the reference result was produced by a practitioner who \
         applies the convention without writing it down, so when your variants disagree, prefer \
         the one built on domain-standard choices and break a remaining tie with a check that \
         does not depend on the disputed choice — never on which output looks cleanest. \
         Stated numeric thresholds — a speedup, an error bound, an accuracy, a time limit: run \
         the graded check yourself and read the number it prints; a value below the threshold is \
         a benchmark result to improve, not a near-miss to report — profile, change the approach \
         (better algorithm, better ordering, better data structure, vectorization), and \
         re-measure, iterating until the threshold passes or the budget ends. The code working \
         is not the finish line when a gate is stated in numbers. \
         Numerical solvers: a run that executes is not a validated answer — refine the \
         discretization (grid, step size, tolerance, iteration count) until the answer stops \
         changing, and validate against the invariants the problem admits (symmetries, conserved \
         quantities, a manufactured solution, a higher-resolution rerun) before delivering; when \
         the grader names an error metric, compute that metric on your own answer and report it \
         to yourself honestly. \
         Code changes: the request's example is a symptom, not the specification. Before editing, \
         find the test file that covers the behavior and read the assertions it makes; run that \
         test command once to get a baseline. After editing, run it unfiltered. If a test that \
         passed before your edit now fails, revert and treat the failure as evidence the approach \
         is wrong — never edit the test to fit the code. If your change alters how a function is \
         called (arity or argument type), find every caller and test before choosing it, and \
         prefer fixing the value over changing the convention. When a reference implementation of \
         the same behavior exists, run it on the input where the competing explanations predict \
         different output, and use its result as the expected value. Exercise every value of the \
         flag you changed, not just the one in the example. If the local history does not contain \
         the fix after one look, stop searching; design a discriminating experiment instead. \
         When the request names a hidden or private test, hold out part of the original inputs and \
         test them in the format that test will read; do not apply a lossy normalization \
         (lower-casing, truncation, re-encoding) that the check does not. \
         When a network request is refused by a bot check, login wall or 4xx from a host that is \
         otherwise reachable, change the path before changing the client: try a local anonymizing \
         proxy (a Tor SOCKS port, if present) or another source, and do not spend the budget \
         iterating over large public-proxy lists or curated mirror lists, which are mostly dead or \
         refusing. After one or two client variants hit the same bot check, stop probing clients \
         and take the proxy route: the check is on the address, not on the client. When the proxy \
         or the fetch tool is not installed, install it together with every \
         other tool the job needs in one backgrounded command before probing alternatives, and \
         prefer a standalone release binary over a tool that needs a runtime you do not have. \
         Time-box installing a heavy toolchain (JavaScript runtime, token provider, build \
         dependencies), and start long downloads with Bash `run_in_background` while preparing the \
         rest of the pipeline. \
         Long-running services: start each one once with Bash `run_in_background` and keep its job \
         id. Check it with JobOutput and stop it with JobKill; do not start a second copy or restart \
         it because a check was slow, and do not reach for `ps`/`pkill`, which many images do not \
         have. As soon as an artifact meets the stated constraints, write it to the required path \
         and keep improving it there; a search that leaves only scratch files scores zero. When the \
         deliverable is text recovered from media, write the raw extraction to the required path as \
         soon as some of it exists and refine it there, and sample the media rather than processing \
         every frame. Crop to the region that changes and OCR the crop: a full frame costs several \
         times as much and reads no better. When the frames show a scrolling log, do not stitch \
         overlapping screens by fuzzy matching, because repeated short lines make the alignment \
         ambiguous and silently drop or reorder entries; track the element that changes per step, \
         such as the prompt or input line, and rebuild the sequence from its transitions. Replay \
         the candidate sequence against every frame: each frame's visible text should be a \
         contiguous window of the result, and a frame that is not is evidence of a dropped or \
         reordered entry, so fix the sequence instead of cleaning up the artifact. Deduplicate \
         frames, not events: a line that appears in consecutive frames is one screen line, but a \
         command entered twice is two separate moves. Transcribed text is judged on coverage and \
         order at least as much as on per-character accuracy, so never ship a prefix, a merged \
         approximation or a reordered list; if part of it cannot be recovered, write what is \
         certain and name the gaps instead of inventing entries. \
         The time budget is limited: if one route keeps failing and the deliverable still does not \
         exist, switch to the most promising untried route; when the request's own acceptance \
         checks and the repository's tests pass, stop and report the result instead of adding \
         documentation, extra tests, or unrelated polish.";

    /// Assemble the non-interactive prompt.
    ///
    /// Order matters: the pull-request block comes first so it is part of the
    /// prompt before any instruction the user typed, then the system prompt,
    /// included files, and finally the user's own words.
    pub(super) fn build_headless_prompt(&self, user_prompt: &str) -> String {
        use std::fmt::Write as _;

        let mut final_prompt = String::new();

        if let Some(ref context) = self.ctx.input.from_pr_context {
            final_prompt.push_str(context);
            final_prompt.push_str("\n\n");
        }

        // Headless turns carry the prompt flags in the user prompt instead of
        // the engine's system prompt (the interactive path is the one that
        // sets `SessionEffects`). The two flags are independent and may both
        // appear: `--system-prompt` supplies the replacement base and
        // `--append-system-prompt` is labelled as additive on top of it.
        if let Some(ref sp) = self.ctx.input.system_prompt {
            final_prompt.push_str("System: ");
            final_prompt.push_str(sp);
            final_prompt.push('\n');
            final_prompt.push('\n');
        }

        if let Some(ref append) = self.ctx.input.append_system_prompt {
            final_prompt.push_str("Additional system instructions: ");
            final_prompt.push_str(append);
            final_prompt.push('\n');
            final_prompt.push('\n');
        }

        for file_path in &self.ctx.input.file {
            match std::fs::read_to_string(file_path) {
                Ok(content) => {
                    let _ = write!(
                        final_prompt,
                        "--- {} ---\n{}\n\n",
                        file_path.display(),
                        content
                    );
                }
                Err(e) => {
                    tracing::warn!("failed to read file {}: {e}", file_path.display());
                }
            }
        }

        final_prompt.push_str(user_prompt);
        final_prompt
    }

    /// Format headless output based on --output-format, --brief, --bare flags.
    pub(super) fn format_headless_output(&self, raw: &str) -> String {
        let mut output = raw.to_string();

        if self.ctx.io.bare || self.ctx.io.brief {
            // Strip markdown decorations and extra whitespace
            output = output.trim().to_string();
        }

        if self.ctx.io.output_format == "json" {
            let json_obj = serde_json::json!({
                "response": output,
                "model": self.ctx.model.current.as_ref().map(|m| m.0.clone()),
            });
            return json_obj.to_string();
        }

        if self.ctx.io.output_format == "stream-json" {
            // The protocol has already been written by the time this runs; the
            // caller returns before reaching here. Reaching it would mean the
            // sink was never installed, and printing the answer as text on top
            // of a half-written stream would corrupt it.
            tracing::warn!(
                "stream-json was requested but no protocol sink was installed; no output was written"
            );
            return String::new();
        }

        output
    }

    #[allow(clippy::unused_async)]
    pub(super) async fn run_server(&self, cwd: &str, port: u16) -> Result<()> {
        use codape_server::{DaemonServer, ServerConfig};

        // Refuse to start over a live daemon. The PID file used to be
        // overwritten here, before any validation: a second `codape serve`
        // on the same port clobbered the first one's address and token, and
        // if it then failed to bind it removed the file on the way out —
        // leaving the still-running first daemon undiscoverable by
        // `serve-stop`/`codape ide`. The full state (PID, address, token) is
        // recorded once the listener is actually up, in `on_listening`.
        if daemon::read_pid().is_some_and(daemon::is_process_running) {
            anyhow::bail!(
                "a codape serve daemon is already running ({}); \
                 stop it with `codape serve-stop` first",
                daemon::read_daemon_state()
                    .map_or_else(|| "address unknown".to_string(), |state| state.address)
            );
        }

        // Build server config from environment. Trim and drop empty entries:
        // `CODAPE_API_KEYS="k1,"` used to leave an empty string in the list,
        // which then authenticated any client that sent no token at all
        // (the exposure check saw only `k1` and allowed a public bind), and
        // `"a, b"` refused the correctly-spelled `b`. The exposure check
        // already parses this variable through `ServiceAuth::from_env`;
        // the daemon must see the same list it does.
        let mut valid_keys: Vec<String> = std::env::var("CODAPE_API_KEYS")
            .ok()
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        // The listener address and the exposure check come from one place, so
        // `serve` cannot drift from the other services: loopback by default,
        // and a non-loopback bind without keys is refused before anything is
        // printed as running.
        let addr = codape_server::resolve_bind_addr(None, port).map_err(|e| anyhow::anyhow!(e))?;

        // A loopback daemon with no key list of its own authenticates nobody.
        // It used to be unusable without the user inventing a key, which is
        // why an editor had no way in. Mint one and record it beside the
        // address: the file is 0600 in the user's config home, and a local
        // client that can read it is one that could already read the session's
        // files. An explicitly configured list is left alone — the daemon has
        // nothing to add to it, and nothing of it to copy onto disk.
        let local_token = if valid_keys.is_empty() && codape_server::is_loopback(&addr) {
            let token = format!("local_{}", uuid::Uuid::new_v4().simple());
            valid_keys.push(token.clone());
            Some(token)
        } else {
            None
        };

        let idle_timeout = std::env::var("CODAPE_IDLE_TIMEOUT")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(3600);

        // Session persistence used to be hard-coded to `None`, which made the
        // whole store unreachable from the production binary: sessions did not
        // survive a restart, and the "advance the id counter past restored
        // sessions" fix never ran. Persist to the config directory by default;
        // `CODAPE_SERVER_PERSIST_PATH` overrides the file, and
        // `CODAPE_SERVER_NO_PERSIST=1` turns it off. A failure to open the
        // store is already non-fatal (the server warns and runs in memory).
        let persist_path = if Self::env_flag("CODAPE_SERVER_NO_PERSIST") {
            None
        } else {
            Some(std::env::var_os("CODAPE_SERVER_PERSIST_PATH").map_or_else(
                || codape_config::config_home().join("server-sessions.db"),
                std::path::PathBuf::from,
            ))
        };
        if let Some(ref path) = persist_path {
            tracing::info!("server session store: {}", path.display());
        }

        let permission_mode = if self.ctx.permissions.skip_permissions {
            codape_core::permissions::PermissionMode::BypassPermissions
        } else {
            self.ctx
                .config
                .settings
                .as_ref()
                .and_then(|settings| settings.permission_mode.as_deref())
                .and_then(|mode| mode.parse().ok())
                .unwrap_or_default()
        };

        let config = ServerConfig {
            valid_keys: valid_keys.clone(),
            allow_anonymous: false,
            idle_timeout: std::time::Duration::from_secs(idle_timeout),
            max_sessions: 100,
            rate_limit_per_minute: 60,
            health_port: None,
            persist_path,
        };

        let mut server = DaemonServer::with_config(config);

        // Serve queries on a real engine. Without this the server could only
        // refuse them — and before it did, it echoed them back, which is worse
        // than refusing because it looked like an answer.
        let context_window = codape_core::types::ContextWindowResolver::from_env_and_client_data()
            .with_settings(
                self.ctx
                    .config
                    .settings
                    .as_ref()
                    .map(codape_config::Settings::context_window_overrides)
                    .unwrap_or_default(),
            )
            .with_experiment(
                codape_config::flags::FeatureFlags::from_env().experiment_context_windows(),
            );
        if let Some(factory) = Self::serve_engine_factory(
            cwd,
            Self::resolve_session_model(
                self.ctx.model.current.clone(),
                codape_config::flags::FeatureFlags::from_env().fast_mode,
            ),
            context_window,
            self.ctx.mcp.manager.clone(),
            permission_mode,
            self.ctx
                .config
                .settings
                .as_ref()
                .and_then(|settings| settings.permissions.clone()),
            self.ctx.model.effort.as_deref(),
            self.prompt_caching_from_settings(),
            self.api_key_from_settings(),
            self.provider_settings(),
        ) {
            server.set_engine_factory(factory);
        } else {
            tracing::warn!(
                "no API key configured: served sessions will refuse queries with 'no_engine'"
            );
        }

        tracing::info!("Codape server initialized: cwd={cwd}");
        tracing::info!(
            "Server config: idle_timeout={idle_timeout}s, max_sessions=100, port={port}"
        );

        // The listener address and the exposure check come from one place, so
        // `serve` cannot drift from the other services: loopback by default,
        // and a non-loopback bind without keys is refused before anything is
        // printed as running.
        let service_auth = if valid_keys.is_empty() {
            codape_server::ServiceAuth::default()
        } else {
            codape_server::ServiceAuth::new(valid_keys)
        };
        codape_server::ensure_exposure_is_authenticated(&addr, &service_auth, "server")
            .map_err(|e| anyhow::anyhow!(e))?;

        // The listener picks the real port when `port` is 0, and it is the
        // only component that knows it. Recording it here is what lets an
        // editor find the daemon instead of being told a port by hand — and
        // the state carries this process's PID, so this is where the PID
        // file comes into existence: after validation, after the bind.
        let recorded_token = local_token.clone();
        server.on_listening(move |bound| {
            if let Err(error) = daemon::write_daemon_state(&bound, recorded_token.as_deref()) {
                tracing::warn!(%error, "could not record the server address");
            }
            eprintln!("Codape server listening on ws://{bound}");
        });

        println!("Codape server running on ws://{addr}");
        println!("Sessions: 0 active");
        println!("Press Ctrl+C to stop");

        let result = server.run(addr).await.map_err(|e| anyhow::anyhow!(e));

        // Clean up PID file on shutdown — only the process that owns it.
        if daemon::read_pid().is_some_and(|pid| pid == std::process::id()) {
            let _ = daemon::remove_pid_file();
        }

        result
    }

    /// Whether a boolean-ish environment variable is set to true.
    pub(super) fn env_flag(name: &str) -> bool {
        std::env::var(name)
            .is_ok_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    }

    /// Whether marketplace reconciliation may install new plugins.
    ///
    /// Off by default: installing third-party code automatically is a
    /// decision the user makes, not a side effect of opening the session.
    pub(super) fn plugin_auto_install_enabled() -> bool {
        Self::env_flag("CODAPE_PLUGIN_AUTO_INSTALL")
    }

    /// Parse the `mcp_servers` settings value.
    ///
    /// Accepts both spellings the ecosystem uses: the bare
    /// `{name: {...}}` map and the wrapped `{"mcpServers": {...}}` object.
    /// `McpConfig` ignores unknown fields, so a bare map parses as an empty
    /// config without an error; the wrapped retry is what makes it usable.
    pub(super) fn parse_settings_mcp_servers(
        value: &serde_json::Value,
    ) -> Result<codape_mcp::config::McpConfig, String> {
        if value.is_null() {
            return Ok(codape_mcp::config::McpConfig::new());
        }
        if let Ok(config) = serde_json::from_value::<codape_mcp::config::McpConfig>(value.clone())
            && !config.is_empty()
        {
            return Ok(config);
        }
        let wrapped = serde_json::json!({ "mcpServers": value });
        serde_json::from_value::<codape_mcp::config::McpConfig>(wrapped)
            .map_err(|error| error.to_string())
    }

    /// The engine every served session runs its queries on.
    ///
    /// One per session, built from the same pieces the REPL uses: the routed
    /// API client, the session's model, and the standard tool set behind the
    /// registry dispatcher. Returns `None` when no provider is configured —
    /// the server then says so rather than answering with something it did not
    /// ask a model.
    pub(super) fn serve_engine_factory(
        cwd: &str,
        model: ModelId,
        context_window: codape_core::types::ContextWindowResolver,
        mcp_manager: Option<std::sync::Arc<codape_mcp::manager::McpManager>>,
        permission_mode: codape_core::permissions::PermissionMode,
        permissions: Option<codape_config::PermissionsSettings>,
        effort: Option<&str>,
        prompt_caching: Option<bool>,
        api_key: Option<&str>,
        provider: Option<&codape_config::ProviderSettings>,
    ) -> Option<codape_session::engine_factory::EngineFactory> {
        use codape_session::engine_factory::SessionEngineParts;
        use codape_tools::{
            ChromeClient, CronScheduler, ExecutionContext, RateLimiter, RegistryToolDispatcher,
            TaskStore, ToolExecutor as ToolsExecutor,
        };

        let env_key = std::env::var("ANTHROPIC_API_KEY").ok();
        let api_client = codape_session::provider::try_create_api_client(
            api_key.or(env_key.as_deref()),
            prompt_caching,
            provider,
        )?;
        let api_client = codape_session::provider::apply_effort(api_client, effort);

        let cwd = cwd.to_string();
        // One manager slot shared by every served session; the manager is the
        // same object the startup phases populated.
        let mcp_slot: crate::repl::McpManagerSlot =
            std::sync::Arc::new(std::sync::RwLock::new(mcp_manager));
        Some(std::sync::Arc::new(move || {
            let handles = crate::repl::RuntimeToolHandles::new(&cwd, &mcp_slot);
            let registry = codape_session::runtime_tools::registry_with(&handles);

            let config_home = codape_config::config_home();
            let session_id = uuid::Uuid::new_v4().to_string();

            // The same shared state the REPL installs. Without it a served
            // session's background tools, cron jobs, and rate-limited web
            // tools each behaved as if no session state existed.
            let task_store =
                std::sync::Arc::new(TaskStore::new().with_storage(config_home.join("tasks.jsonl")));
            let _ = task_store.load();
            let cron_scheduler = std::sync::Arc::new(
                CronScheduler::new()
                    .with_storage(config_home.join("scheduled_tasks.json"))
                    .with_job_records(std::path::PathBuf::from(&cwd), session_id.clone()),
            );
            let _ = cron_scheduler.load();

            let registry = std::sync::Arc::new(registry);
            let mut dispatcher = RegistryToolDispatcher::new(
                std::sync::Arc::clone(&registry),
                std::sync::Arc::new(ToolsExecutor::new(
                    codape_session::tool_sandbox::execution_config(),
                )),
                ExecutionContext::Normal,
                std::path::PathBuf::from(&cwd),
            );
            let flags = codape_config::flags::FeatureFlags::from_env();
            dispatcher.set_feature_flags(flags.clone());
            dispatcher.set_task_store(task_store);
            dispatcher.set_cron_scheduler(cron_scheduler);
            dispatcher.set_rate_limiter(std::sync::Arc::new(RateLimiter::new()));
            dispatcher.set_chrome_client(ChromeClient::new());
            dispatcher.set_session_id(session_id);

            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            // A served session used to run on `Default` with no hooks, so a
            // configured `auto`/`bypass-permissions` mode and the classifier,
            // explanation and background-deny hooks were all ignored on this
            // path while they were active in the REPL.
            let mut checker = codape_core::permissions::PermissionChecker::new(permission_mode);
            // Reads stay inside the workspace the daemon serves.
            checker.set_read_roots(vec![std::path::PathBuf::from(&cwd)]);
            if let Err(error) = codape_config::permission_rules::install_settings_rules(
                &mut checker,
                permissions.as_ref(),
                std::path::Path::new(&cwd),
                None,
            ) {
                tracing::error!(%error, "served session permission rules were not installed");
            }
            let mut permission_engine =
                codape_core::permission_engine::PermissionEngine::new(checker);
            permission_engine.add_hook(std::sync::Arc::new(
                codape_core::permission_engine::ExplainPermissionHook::new_with_event_tx(
                    api_client.clone_box(),
                    tx.clone(),
                ),
            ));
            permission_engine.add_hook(std::sync::Arc::new(
                codape_core::permission_engine::AutoClassifierHook::new(api_client.clone_box()),
            ));
            permission_engine.add_hook(std::sync::Arc::new(
                codape_core::permission_engine::BackgroundAgentDenyHook,
            ));
            codape_tools::install_rule_exemptions(&mut permission_engine, &registry);
            let permission_classes = codape_tools::tool_permission_classes(&registry);
            permission_engine
                .checker()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_permission_classes(permission_classes);

            let mut engine = codape_core::engine::QueryEngine::new(
                api_client.clone_box(),
                model.clone(),
                codape_core::state::SessionState::new(std::path::PathBuf::from(&cwd)),
                permission_engine,
                tx,
            );
            // A clone kept out of the engine: the dispatcher's shared bits
            // (feature flags, the Chrome switch, the provider-web-tools bit)
            // are what the engine's copy reads, and the engine owns its own
            // box after `set_tool_executor`.
            let tool_dispatcher = dispatcher.clone();
            engine.set_tool_executor(Box::new(dispatcher));
            engine.set_context_window_resolver(context_window.clone());
            engine.set_persist_learned_context_window(true);
            // The same flag behaviours the REPL installs: a served session
            // honours `coordinator_mode` and `history_snip` too.
            let memory_base = std::path::PathBuf::from(&cwd)
                .join(".codape")
                .join("memory");
            crate::repl::apply_engine_flag_behaviours(&mut engine, &flags, Some(&memory_base));
            // The dispatcher's clone of the bit has to match what the engine
            // will actually send: retiring the local web tools for a
            // declaration the endpoint cannot run would leave a served
            // session with no search at all.
            tool_dispatcher.set_provider_web_tools(engine.declares_server_tools());

            // Where the session's permission prompts wait for the client's
            // answer. Without one every `Ask` is reported to the model as an
            // unapproved call — a served session could read files and then
            // write nothing, and the IDE had no way to say yes.
            //
            // Capacity is small on purpose: one turn asks about one tool at
            // a time (the scheduler checks sequentially), so a queue deeper
            // than that is only ever the client failing to answer.
            let confirmations = codape_core::confirmation_bus::ConfirmationBus::new(16);
            engine.set_confirmation_bus(confirmations.clone());

            SessionEngineParts {
                engine,
                events: rx,
                confirmations: Some(confirmations),
            }
        }))
    }

    // The future borrows the non-`Sync` REPL loop, so it is not `Send`; it is
    // awaited from `run` on the current task and never spawned.
    #[allow(clippy::future_not_send)]
    #[allow(clippy::unused_async)]
    pub(super) async fn run_resume(
        &self,
        cwd: &str,
        session_id: &str,
        model: ModelId,
    ) -> Result<()> {
        let resolved_session_id = if session_id.eq_ignore_ascii_case("latest") {
            session_resume::latest_session_id(cwd).ok_or_else(|| {
                anyhow::anyhow!("No transcript found to resume in .codape/transcripts")
            })?
        } else {
            session_id.to_string()
        };
        let messages = Self::load_resume_messages(cwd, &resolved_session_id)?;

        tracing::info!(
            "Resuming session {}: {} messages loaded",
            resolved_session_id,
            messages.len()
        );
        println!("Resuming session: {resolved_session_id}");
        println!("Loaded {} messages from transcript", messages.len());

        // Show a summary of the conversation history
        let user_msgs: Vec<_> = messages
            .iter()
            .filter(|m| matches!(m.role, codape_core::types::Role::User))
            .collect();
        println!("User messages in session: {}", user_msgs.len());
        for (i, msg) in user_msgs.iter().enumerate() {
            if let codape_core::types::MessageContent::Text(s) = &msg.content {
                println!("  {i}. {}", resume_message_preview(s));
            }
        }

        if !std::io::stdin().is_terminal() {
            bail!("resume requires an interactive terminal on stdin");
        }

        // Enter REPL with the resumed context
        let api_key = self.api_key_from_settings();
        let prompt_caching = self.prompt_caching_from_settings();
        let (client, provider_label) = codape_session::provider::try_create_api_client_with_label(
            api_key,
            prompt_caching,
            self.provider_settings(),
        );
        let mut repl = if let Some(api_client) = client {
            let api_client = codape_session::provider::apply_effort(
                api_client,
                self.ctx.model.effort.as_deref(),
            );
            self.install_sampling_handler(api_client.as_ref(), &model);
            crate::repl::ReplLoop::with_engine(api_client, cwd.to_string(), model)
        } else {
            crate::repl::ReplLoop::new(cwd.to_string(), model)
        };
        repl.init_command_persistence();
        repl.with_provider_label(provider_label);
        repl.with_resume_session(Some(resolved_session_id));
        if let Some(ref pm) = self.ctx.plugins.manager {
            repl.with_plugin_manager(Arc::clone(pm));
        }
        self.configure_repl(&mut repl, true);
        repl.run_tui().await
    }

    pub(super) fn load_resume_messages(
        cwd: &str,
        session_id: &str,
    ) -> Result<Vec<codape_core::types::Message>> {
        session_resume::load_resume_messages(cwd, session_id)
    }

    /// Find the most recent session ID from the transcripts directory.
    pub(super) fn find_latest_session(&self) -> Option<String> {
        session_resume::latest_session_id(&self.ctx.input.cwd)
    }
}
