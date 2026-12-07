//! Startup phases: the ordered initialization steps and their helpers.

#[cfg(feature = "enterprise")]
use super::REMOTE_SETTINGS_TIMEOUT_MS;
use crate::cli::Cli;
use anyhow::Result;
#[cfg(feature = "enterprise")]
use codape_config::config_home;
use codape_config::{ConfigService, RuntimeOverrides};
#[cfg(feature = "enterprise")]
use codape_config::{RemoteManagedSettingsClient, RemoteSettingsManager};
use codape_core::types::ModelId;
use codape_session::mcp_elicitation::SessionElicitationHandler;
use std::io::IsTerminal;
use std::sync::Arc;

use super::plugin_channels::PluginChannelRouter;
use super::settings_merge::{plugin_manager_with_signing_key, schema_is_present};
use super::telemetry_guards::TelemetrySessionGuard;
use super::{StartupOrchestrator, StartupPhase};

impl StartupOrchestrator {
    /// Run a single startup phase.
    pub(super) async fn run_phase(&mut self, phase: StartupPhase, args: &Cli) -> Result<()> {
        match phase {
            StartupPhase::Bootstrap => self.phase_bootstrap().await,
            StartupPhase::LoadSettings => self.phase_load_settings(args).await,
            #[cfg(feature = "enterprise")]
            StartupPhase::MergeRemoteManagedSettings => self.phase_merge_remote_settings().await,
            #[cfg(not(feature = "enterprise"))]
            StartupPhase::MergeRemoteManagedSettings => {
                tracing::debug!("remote settings phase skipped (enterprise feature not enabled)");
                Ok(())
            }
            StartupPhase::BuildCapabilities => self.phase_build_capabilities().await,
            StartupPhase::LoadCommands => self.phase_load_commands().await,
            StartupPhase::LoadSkills => {
                self.phase_load_skills();
                Ok(())
            }
            StartupPhase::InitPlugins => self.phase_init_plugins().await,
            StartupPhase::ReconcileMarketplaces => self.phase_reconcile_marketplaces().await,
            StartupPhase::InitMcp => self.phase_init_mcp().await,
            StartupPhase::InitMemory => self.phase_init_memory().await,
            StartupPhase::InitRemoteServices => self.phase_init_remote_services().await,
            StartupPhase::Ready => self.phase_ready().await,
        }
    }

    /// Bootstrap: initialize tracing, signal handlers, and core subsystems.
    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn phase_bootstrap(&self) -> Result<()> {
        // Build log level from CLI flags: --debug → debug, --verbose → debug, default → info
        let log_level = if self.ctx.io.debug || self.ctx.io.verbose {
            "debug"
        } else {
            "info"
        };
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level));

        // Initialize tracing if not already done
        let subscriber: Box<dyn tracing::Subscriber + Send + Sync> =
            if let Some(ref debug_path) = self.ctx.io.debug_file {
                if let Some(parent) = debug_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(debug_path)
                    .unwrap_or_else(|_| std::fs::File::open("/dev/null").unwrap());
                Box::new(
                    tracing_subscriber::fmt()
                        .with_env_filter(filter)
                        .with_writer(move || {
                            file.try_clone()
                                .unwrap_or_else(|_| std::fs::File::open("/dev/null").unwrap())
                        })
                        .finish(),
                )
            } else {
                Box::new(tracing_subscriber::fmt().with_env_filter(filter).finish())
            };

        // Only init once — ignore if already initialized
        let _ = tracing::subscriber::set_global_default(subscriber);

        tracing::info!("bootstrap complete");
        Ok(())
    }

    /// LoadSettings: load user + project config, resolve with overrides,
    /// and initialize telemetry with settings.json integration.
    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn phase_load_settings(&mut self, args: &Cli) -> Result<()> {
        let config_dir = codape_config::config_home();

        // Use custom settings path if --settings is provided
        let user_path = args
            .settings
            .clone()
            .unwrap_or_else(|| config_dir.join("settings.json"));

        // Find project config in CWD or ancestors
        let project_path = Self::find_project_config(&self.ctx.input.cwd);

        // The managed-settings file carrier (enterprise). Defaults to
        // <config_dir>/managed_settings.json; deployments can point it at an
        // admin-controlled location via the env var.
        let managed_path = std::env::var("CODAPE_MANAGED_SETTINGS_PATH").map_or_else(
            |_| config_dir.join("managed_settings.json"),
            std::path::PathBuf::from,
        );

        // Platform carriers are attached after the file carrier: an explicit
        // `--settings`/environment file path keeps precedence, and the OS
        // policy carrier is added only when it was not explicitly configured.
        let config_service = ConfigService::new(user_path.clone(), project_path)
            .with_local_config_path(Self::local_config_path(&self.ctx.input.cwd))
            .with_managed_settings_path(managed_path)
            .with_platform_managed_settings();
        // Explicit environment overrides for the platform carriers exist for
        // deployments and tests that need a non-default location.
        let config_service = match std::env::var("CODAPE_MANAGED_SETTINGS_PLIST_PATH") {
            Ok(path) => config_service.with_managed_settings_plist(path.into()),
            Err(_) => config_service,
        };
        let config_service = match std::env::var("CODAPE_MANAGED_SETTINGS_REGISTRY_KEY") {
            Ok(key) => config_service.with_managed_settings_registry_key(key),
            Err(_) => config_service,
        };
        let workspace_trusted = self
            .resolve_workspace_trust(&config_service, std::path::Path::new(&self.ctx.input.cwd));
        self.ctx.config.workspace_trusted = workspace_trusted;
        let (mut settings, layer_diagnostics) =
            config_service.resolve_with_workspace_trust_and_diagnostics(workspace_trusted)?;
        // A layer that did not load is a real config error: the user's
        // api_key, deny rules, or hooks are not in effect and the session
        // runs on defaults while looking fine. This used to be a `debug!`
        // log line, invisible at the default level.
        for diagnostic in &layer_diagnostics {
            eprintln!(
                "codape: {} settings are not in effect — {}",
                diagnostic.layer, diagnostic.error
            );
        }
        let plugin_host = config_service.load_plugin_host_config();
        self.ctx.plugins.settings = plugin_host.plugins;
        self.ctx.config.marketplaces = plugin_host.marketplaces;

        // First-run consent gate. Telemetry is opt-in: `telemetry_enabled` is
        // `None` until the user decides (the built-in defaults no longer force
        // it on), so this gate is reachable. It fires on first run — no user
        // settings file yet and no decision recorded anywhere.
        if !user_path.exists()
            && settings.telemetry_enabled.is_none()
            && let Some(choice) = Self::prompt_telemetry_consent()
        {
            settings.telemetry_enabled = Some(choice);
            // Persist the decision on its own. Writing the resolved
            // settings back would copy everything that went into resolving
            // them — including whatever a project's `.codape/settings.json`
            // contributed, which the repository controls — into the
            // person's permanent settings as a side effect of answering a
            // question about telemetry.
            let _ = Self::write_telemetry_consent(&user_path, choice);
        }

        // Apply CLI runtime overrides
        let overrides = RuntimeOverrides {
            model: args.model.clone(),
            permission_mode: args.permissions.clone(),
            max_budget_usd: args.max_budget_usd,
            telemetry_enabled: if args.no_telemetry { Some(false) } else { None },
            api_key: args.api_key.clone(),
            system_prompt: args.system_prompt.clone(),
            append_system_prompt: args.append_system_prompt.clone(),
            allowed_tools: args
                .allowed_tools
                .as_ref()
                .map(|s| s.split(',').map(|t| t.trim().to_string()).collect()),
            fallback_model: args.fallback_model.clone(),
            effort: args.effort.clone(),
        };
        // These values are session-scoped, not settings keys. Take them before
        // `apply` consumes the overrides so none of them is silently dropped.
        let session = overrides.session_overrides();
        settings = overrides.apply(settings);

        // Apply the Claude-compatible `env` block before anything below reads
        // the environment: model selection, providers, feature flags and the
        // telemetry channels all consult it later in startup.
        Self::apply_settings_env(&settings);

        if let Some(system_prompt) = session.system_prompt {
            self.ctx.input.system_prompt = Some(system_prompt);
        }
        self.ctx.input.append_system_prompt = session.append_system_prompt;
        if let Some(fallback_model) = session.fallback_model {
            self.ctx.model.fallback = Some(ModelId(fallback_model));
        }
        if let Some(allowed_tools) = session.allowed_tools
            && !allowed_tools.is_empty()
        {
            self.ctx.permissions.allowed_tools = allowed_tools;
        }
        codape_session::provider::validate_effort(session.effort.as_deref())?;
        self.ctx.model.effort = session.effort;

        tracing::info!(
            "settings loaded: model={}, effective_model={}",
            settings.model.as_deref().unwrap_or("default"),
            std::env::var("CODAPE_MODEL")
                .or_else(|_| std::env::var("ANTHROPIC_MODEL"))
                .or_else(|_| std::env::var("OPENAI_MODEL"))
                .ok()
                .filter(|model| !model.is_empty())
                .or_else(|| settings.model.clone())
                .unwrap_or_else(|| "default".into())
        );

        // --setting-sources: print where each value came from
        if args.setting_sources {
            let diff = settings.diff_from_defaults("resolved");
            println!("{}", diff.render());
        }

        // Initialize telemetry subsystem with resolved settings.
        // Undecided (`None`) means no consent was recorded — stay off.
        let telemetry_enabled = settings.telemetry_enabled.unwrap_or(false);
        // The panic hook is installed before settings are known, so it starts
        // inert and is enabled here. A user who never opted in must not have
        // crash files written on their behalf.
        codape_telemetry::set_capture_enabled(telemetry_enabled);
        // Pending crash files written by an earlier (enabled) run are pruned
        // on every startup. The TTL used to be enforced only inside
        // `ingest_pending`, which the disabled path never reaches.
        let pending_dir = codape_config::config_home().join("crashes").join("pending");
        let cutoff = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(
                codape_telemetry::DEFAULT_PENDING_MAX_AGE_SECS,
            ))
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        match codape_telemetry::prune_pending(&pending_dir, cutoff) {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "pruned expired pending crash reports"),
            Err(error) => tracing::warn!(
                directory = %pending_dir.display(),
                %error,
                "could not prune pending crash reports"
            ),
        }
        if telemetry_enabled {
            if let Some((handle, uploader)) = Self::init_telemetry(&settings) {
                self.ctx.state.telemetry.session =
                    Some(TelemetrySessionGuard::start(handle.clone()));
                self.ctx.state.telemetry.uploader = Self::spawn_telemetry_uploader(uploader);
                self.ctx.state.telemetry.handle = Some(handle);
            }
        } else {
            tracing::info!("telemetry disabled by user preference");
        }

        self.ctx.config.settings = Some(settings);
        Ok(())
    }

    /// Ask whether this workspace's own settings may be applied.
    ///
    /// The question only exists because `.codape/settings.json` is committed to
    /// the repository: `git clone` + `codape` would otherwise run whoever wrote
    /// that repository's hooks. It prints the count of what is at stake rather
    /// than a generic yes/no, so the answer is informed.
    pub(super) fn prompt_workspace_trust(summary: &str, settings_path: &std::path::Path) -> bool {
        if !std::io::stdin().is_terminal() {
            return false;
        }
        eprintln!();
        eprintln!("This workspace ships its own Codape settings.");
        eprintln!("  file: {}", settings_path.display());
        eprintln!("  It contains {summary}.");
        eprintln!(
            "  Applying it means running commands from a file the repository\n  \
             controls, not one you wrote."
        );
        eprintln!("  You can change the answer with /trust in the REPL, or with");
        eprintln!("  CODAPE_TRUST_WORKSPACE=1 when there is nobody to ask.");
        eprint!("Trust this workspace? [y/N]: ");

        let mut input = String::new();
        if std::io::stdin().read_line(&mut input).is_err() {
            return false;
        }
        // The safe default is "no": an empty answer or a closed stdin must not
        // be read as consent to run a repository's hooks.
        input.trim().eq_ignore_ascii_case("y")
    }

    /// Decide workspace trust, prompting once, and record the answer.
    ///
    /// Returns whether the repository-controlled layers may bring `hooks`,
    /// `permissions.allow` and `mcp_servers`.
    pub(super) fn resolve_workspace_trust(
        &self,
        config_service: &ConfigService,
        workspace: &std::path::Path,
    ) -> bool {
        let mut request = config_service.workspace_trust_request();
        // A repository that ships executable plugins under `.codape/plugins`
        // asks for the same consent its settings keys do: those manifests are
        // spawned as processes at startup. Its presence — not the settings
        // files — is what would run, so it is detected here where the
        // workspace path is known.
        request = request.union(
            &codape_config::workspace_trust::TrustRequest::from_plugin_dir(
                &workspace.join(".codape/plugins"),
            ),
        );
        if request.is_empty() {
            return true;
        }

        let record_path = codape_config::trust_record_path(&codape_config::config_home());
        let mut record = codape_config::TrustRecord::load(&record_path);

        // Key the decision by the workspace itself, not the settings file: the
        // repository's settings path is one directory inside it, and a move of
        // that directory should not silently inherit a trust decision.
        let key = workspace.to_string_lossy().to_string();
        let env = std::env::var(codape_config::TRUST_ENV).ok();
        let pre_trusted = codape_config::pre_trust_from_env(env.as_deref());
        let requested = request.clone();
        let settings_path = config_service
            .project_config_path()
            .unwrap_or(workspace)
            .to_path_buf();

        let trusted = codape_config::workspace_is_trusted(
            &key,
            &requested,
            &record,
            !self.ctx.input.non_interactive,
            pre_trusted,
            &mut |summary: &str| Self::prompt_workspace_trust(summary, &settings_path),
        );

        // Only a real answer is persisted. An unattended run that had no
        // record and no environment answer refused for this run; writing that
        // "no" down would silently override the person's next interactive run.
        if pre_trusted.is_some() || !self.ctx.input.non_interactive {
            if record.decision(&key) != Some(trusted) {
                record.set(&key, trusted);
                if let Err(error) = record.save(&record_path) {
                    tracing::warn!("could not save the workspace trust record: {error}");
                }
            }
            if !trusted {
                eprintln!(
                    "codape: this workspace is not trusted — ignoring {}",
                    request.summary()
                );
            }
        } else if !trusted {
            eprintln!(
                "codape: this workspace is not trusted and there is nobody to ask — ignoring {}. \
                 Set CODAPE_TRUST_WORKSPACE=1 to allow it.",
                request.summary()
            );
        }
        trusted
    }

    /// MergeRemoteManagedSettings: fetch remote settings with fail-open semantics.
    ///
    /// Uses a loading barrier so other subsystems can wait for remote settings
    /// without blocking the full startup. On timeout or error, fails open.
    #[cfg(feature = "enterprise")]
    pub(super) async fn phase_merge_remote_settings(&mut self) -> Result<()> {
        let _settings = self.ctx.config.settings.clone().unwrap_or_default();

        // Build remote settings client from environment / config
        let base_url = std::env::var("CODAPE_REMOTE_SETTINGS_URL").unwrap_or_default();
        let api_key = std::env::var("CODAPE_REMOTE_API_KEY").unwrap_or_default();

        let mgr = RemoteSettingsManager::new(
            base_url,
            api_key.clone(),
            Some(config_home().join("remote_settings_cache.json")),
        );

        if mgr.client.is_some() {
            tracing::info!("remote settings client configured, fetching asynchronously");

            // Start async fetch in the background
            mgr.start_fetch().await;

            // Wait for barrier with timeout — fail open on timeout
            let barrier_result = tokio::time::timeout(
                std::time::Duration::from_millis(REMOTE_SETTINGS_TIMEOUT_MS),
                mgr.barrier.wait(),
            )
            .await;

            match barrier_result {
                Ok(state) => {
                    match state {
                        codape_config::FetchState::Ready {
                            settings: remote, ..
                        } => {
                            tracing::info!("remote settings applied");
                            self.ctx.config.remote_settings = Some(remote);
                        }
                        codape_config::FetchState::Failed { error, .. } => {
                            tracing::warn!("remote settings fetch failed (failing open): {error}");
                        }
                        _ => {
                            // Still fetching — we'll merge later when ready
                            tracing::debug!(
                                "remote settings still fetching, will merge asynchronously"
                            );
                        }
                    }
                }
                Err(_) => {
                    tracing::warn!(
                        "remote settings timeout after {}ms (failing open)",
                        REMOTE_SETTINGS_TIMEOUT_MS
                    );
                }
            }

            // Merge remote into local settings
            if let Some(remote) = mgr.get_settings().await {
                let local = self.ctx.config.settings.clone().unwrap_or_default();
                let merged = RemoteManagedSettingsClient::merge_into_local(&remote, local);
                self.ctx.config.settings = Some(merged);
                self.ctx.config.remote_settings = Some(remote);
            }

            // Store barrier for later use by other subsystems
            self.ctx.config.remote_barrier = Some(mgr.barrier.clone());
        } else {
            tracing::debug!("no remote settings client configured, using local only");
            // Resolve immediately
            mgr.start_fetch().await;
        }

        Ok(())
    }

    /// BuildCapabilities: derive feature flags and capabilities from resolved settings.
    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn phase_build_capabilities(&mut self) -> Result<()> {
        // Resolve model from settings. A settings file that never mentions
        // `model` resolves to the built-in default; copying that into
        // `ctx.model.current` would make it look explicitly chosen and would stop
        // `--betas +fast_mode` from selecting the lightweight profile.
        //
        // `--model` is explicit by construction, and a diff against the
        // defaults cannot tell that apart from "nothing was chosen" when the
        // value happens to equal the default — which is how `--model
        // claude-sonnet-4-6` used to be silently replaced by whatever
        // `ModelId::sonnet()` names today.
        if let Some(ref settings) = self.ctx.config.settings {
            let model_is_explicit = self.ctx.model.explicit
                || settings
                    .diff_from_defaults("resolved")
                    .changes
                    .iter()
                    .any(|change| change.key == "model");
            if model_is_explicit && let Some(ref model_name) = settings.model {
                self.ctx.model.current = Some(ModelId(model_name.clone()));
            }
        }

        tracing::info!("capabilities built");
        Ok(())
    }

    /// LoadCommands: resolve the directories that can supply a custom command.
    ///
    /// The registry a command lands in is created by `ReplLoop`, one per
    /// session, so this phase cannot register anything itself. It resolves the
    /// two places a Markdown command can live and `configure_repl` hands them to
    /// the loop that owns the registry — a single scan, and the list `/help`
    /// prints is the same list that was discovered here.
    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn phase_load_commands(&mut self) -> Result<()> {
        // Project before user, so a project file is the later of the two and
        // wins the duplicate-name check.
        let candidates = [
            std::path::Path::new(&self.ctx.input.cwd)
                .join(".codape")
                .join("commands"),
            codape_config::config_home().join("commands"),
        ];
        self.ctx.state.command_dirs = candidates.into_iter().filter(|dir| dir.is_dir()).collect();
        tracing::debug!(
            dirs = self.ctx.state.command_dirs.len(),
            "custom command dirs"
        );
        Ok(())
    }

    /// LoadSkills: discover skills from the config home and `.codape/skills/`.
    ///
    /// This used to count directory entries and log the number, which meant a
    /// skill on disk was never parsed, never handed to the session, and never
    /// mentioned to the model — the `Skill` tool could only find a file if the
    /// model guessed its name. The loader resolves bundled, user and repo
    /// skills by precedence; the result stays on the context for
    /// `configure_repl` to advertise.
    pub(super) fn phase_load_skills(&mut self) {
        let mut loader = codape_plugins::skills::SkillLoader::new(
            // A directory someone unpacked a skill into by hand. It is not the
            // source of the bundled tree — those are compiled in and added
            // below — but it is the path the loader has always read, and a
            // user who put a file there should still win the name.
            codape_config::config_home().join("bundled-skills"),
            codape_config::config_home().join("skills"),
        );
        loader.load_all(Some(std::path::Path::new(&self.ctx.input.cwd)));
        // The product's own skills. Compiled in, so a fresh install has them
        // without a session writing to the config home.
        loader.add_bundled_skills();

        for (source, count) in loader.count_by_source() {
            tracing::info!("skills loaded: {count} from {source}");
        }
        self.ctx.state.skills = loader.into_enabled();
        if self.ctx.state.skills.is_empty() {
            tracing::debug!("no skills found");
        }
    }

    /// The builtin tool schemas the plugin type declaration is generated from.
    ///
    /// The session's dispatcher is built per query and is not reachable from
    /// plugin startup, so this mirrors the registration source both the REPL
    /// and the served engine use: [`codape_tools::register_builtin_tools`].
    /// MCP and other dynamic tools only exist after a session connects, so
    /// they are not part of the generated declaration.
    pub(super) fn builtin_tool_type_schemas() -> Vec<codape_plugins::declarations::ToolTypeSchema> {
        let mut registry = codape_tools::ToolRegistry::new();
        codape_tools::register_builtin_tools(&mut registry);
        registry
            .all_descriptors()
            .into_iter()
            .map(|descriptor| codape_plugins::declarations::ToolTypeSchema {
                name: descriptor.name,
                input_schema: descriptor.input_schema,
                output_schema: schema_is_present(&descriptor.output_schema)
                    .then_some(descriptor.output_schema),
            })
            .collect()
    }

    /// InitPlugins: discover, load, and spawn plugins from plugin directories.
    pub(super) async fn phase_init_plugins(&mut self) -> Result<()> {
        let mut manager = plugin_manager_with_signing_key();
        let mut plugin_dirs: Vec<std::path::PathBuf> = Vec::new();

        // Project-local plugins. Gated on workspace trust: these manifests
        // carry executable entrypoints, and a plugin spawned here runs as a
        // process with the session's environment before any hook or MCP trust
        // decision — loading one from an untrusted clone would be a way
        // around the consent the settings keys require.
        let project_plugins = std::path::Path::new(&self.ctx.input.cwd).join(".codape/plugins");
        if project_plugins.exists() {
            if self.ctx.config.workspace_trusted {
                manager.add_plugin_dir(project_plugins.clone());
                plugin_dirs.push(project_plugins);
            } else {
                tracing::warn!(
                    dir = %project_plugins.display(),
                    "untrusted workspace: ignoring repository-owned plugins"
                );
            }
        }

        // Global plugins in config home
        let global_plugins = codape_config::config_home().join("plugins");
        if global_plugins.exists() {
            manager.add_plugin_dir(global_plugins.clone());
            plugin_dirs.push(global_plugins);
        }

        // Additional plugin directory from --plugin-dir
        if let Some(ref extra_dir) = self.ctx.plugins.dir {
            if extra_dir.exists() {
                manager.add_plugin_dir(extra_dir.clone());
                plugin_dirs.push(extra_dir.clone());
            } else {
                tracing::warn!("plugin directory does not exist: {extra_dir:?}");
            }
        }

        // Discover and load each plugin. A plugin switched off in the browser
        // is skipped here rather than after loading: "off" has to mean its
        // commands, skills and hooks never reach the session, and unloading
        // afterwards would already have registered them.
        let prefs = codape_session::plugin_prefs::PluginPrefs::load(
            &codape_config::config_home().join("settings.json"),
        );
        let mut loaded = 0;
        for dir in &plugin_dirs {
            if !dir.exists() {
                continue;
            }
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let manifest_path = entry.path().join("plugin.json");
                    if manifest_path.exists() {
                        match std::fs::read_to_string(&manifest_path) {
                            Ok(content) => match serde_json::from_str::<
                                codape_plugins::plugins::PluginManifest,
                            >(&content)
                            {
                                Ok(manifest) => {
                                    // The manifest's name, not the directory's:
                                    // that is the key the manager lists and the
                                    // one the browser writes, and the two
                                    // differ whenever a directory is renamed.
                                    if !prefs.is_enabled(&manifest.name) {
                                        tracing::info!(
                                            plugin = %manifest.name,
                                            "skipping plugin: switched off in settings"
                                        );
                                        continue;
                                    }
                                    manager.load_plugin(manifest, entry.path());
                                    loaded += 1;
                                }
                                // `deny_unknown_fields` turns a misspelled
                                // field into a parse error. Dropping it in
                                // silence was how an author's field vanished:
                                // say which plugin and why.
                                Err(error) => tracing::warn!(
                                    plugin = %entry.path().display(),
                                    %error,
                                    "ignoring plugin: plugin.json is not a valid manifest"
                                ),
                            },
                            Err(error) => tracing::warn!(
                                plugin = %entry.path().display(),
                                %error,
                                "ignoring plugin: plugin.json could not be read"
                            ),
                        }
                    }
                }
            }
        }

        // Resolve host-provided `userConfig` option values before spawning so
        // each process receives them in its environment. `ctx.plugins.settings`
        // was filled by the settings phase; load it here as a fallback for a
        // caller that reached plugin init without that phase running.
        let plugin_settings = self.ctx.plugins.settings.clone().or_else(|| {
            let config_service = self.plugin_host_config_service();
            config_service.load_plugin_host_config().plugins
        });
        if let Some(plugins) = plugin_settings.as_ref() {
            match manager.apply_options_from_settings(plugins) {
                Ok(count) => tracing::info!("applied userConfig for {count} plugin option(s)"),
                Err(error) => tracing::warn!("plugin userConfig ignored: {error}"),
            }
        }

        // Spawn process plugins and discover commands/skills dynamically
        let mut spawned = 0;
        for name in manager.list_plugins() {
            match manager.spawn_plugin(&name).await {
                Ok(()) => {
                    spawned += 1;
                    tracing::info!(plugin = %name, "spawned process plugin");
                }
                Err(e) => {
                    tracing::warn!(plugin = %name, "failed to spawn plugin: {e}");
                }
            }
        }

        tracing::info!("plugins initialized: {loaded} loaded, {spawned} spawned");

        let manager = Arc::new(manager);
        // Plugin `settings` are raw, repository-writable input. Only the
        // non-security keys are taken, and only where the session has no
        // value yet, so a plugin cannot raise a permission mode, turn on
        // telemetry, or replace an explicitly configured model.
        if let Some(value) = manager.plugin_settings() {
            self.apply_plugin_settings(&value);
        }
        // Declared `.d.ts` files are exported so the declaration has a real
        // consumer (a stable include path for plugin authors). The same root
        // also receives the host's generated type surface: the builtin tool
        // schemas, the engine/hook shape, the MCP server shape, and a
        // `tsconfig.json` that includes every emitted directory.
        let tool_schemas = Self::builtin_tool_type_schemas();
        self.ctx.plugins.types_dir = match manager.export_plugin_types(
            &codape_config::config_home().join("plugin-types"),
            &tool_schemas,
        ) {
            Ok(paths) if paths.is_empty() => None,
            Ok(paths) => {
                tracing::info!(count = paths.len(), "plugin type declarations exported");
                Some(
                    codape_config::config_home()
                        .join("plugin-types")
                        .display()
                        .to_string(),
                )
            }
            Err(error) => {
                tracing::warn!(%error, "plugin type declarations were not exported");
                None
            }
        };
        // Exported, but until now never checked: a plugin could ship a
        // declaration with a syntax error and the only symptom was an editor
        // underline. The compile runs off the startup thread and only when a
        // compiler exists; "no compiler" is said rather than treated as a pass.
        if let Some(root) = self.ctx.plugins.types_dir.clone()
            && !Self::env_flag("CODAPE_PLUGIN_NO_TYPECHECK")
        {
            let root = std::path::PathBuf::from(root);
            tokio::spawn(async move {
                let outcome = tokio::task::spawn_blocking(move || {
                    codape_plugins::typecheck::typecheck(
                        &root,
                        codape_plugins::typecheck::DEFAULT_TIMEOUT,
                    )
                })
                .await;
                match outcome {
                    Ok(codape_plugins::typecheck::TypeCheckOutcome::Failed(diagnostics)) => {
                        tracing::warn!(
                            count = diagnostics.len(),
                            first = %diagnostics[0].render(),
                            "plugin type declarations have errors"
                        );
                    }
                    Ok(codape_plugins::typecheck::TypeCheckOutcome::Passed) => {
                        tracing::info!("plugin type declarations type-check");
                    }
                    Ok(codape_plugins::typecheck::TypeCheckOutcome::TimedOut(limit)) => {
                        tracing::warn!(seconds = limit.as_secs(), "plugin type check timed out");
                    }
                    Ok(codape_plugins::typecheck::TypeCheckOutcome::Unavailable(reason)) => {
                        tracing::debug!(%reason, "plugin type check unavailable");
                    }
                    Err(error) => {
                        tracing::warn!(%error, "plugin type check task failed");
                    }
                }
            });
        }
        // Declared binaries are pinned by SHA-256; fetch them once, after the
        // plugins are active. Failures are warnings: a plugin can still work
        // without its helper.
        if !Self::env_flag("CODAPE_PLUGIN_NO_BINARIES") {
            for name in manager.list_plugins() {
                match manager.fetch_plugin_binaries(&name).await {
                    Ok(paths) if !paths.is_empty() => {
                        tracing::info!(plugin = %name, count = paths.len(), "plugin binaries ready");
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!(
                        plugin = %name,
                        %error,
                        "plugin binaries were not fetched"
                    ),
                }
            }
        }
        // Error-state plugins are retried while the session runs. The loop
        // holds a Weak reference and exits when the manager is dropped; the
        // handle is detached deliberately.
        let _retry_loop =
            Self::spawn_plugin_restart_loop(&manager, std::time::Duration::from_secs(1));
        // The channel layer needs a production subscriber, or every channel
        // would report `Idle` forever and a routed notification would reach
        // nobody. The subscription happens after the MCP servers start
        // (`phase_init_mcp`), because a channel that delivers to an MCP tool
        // needs the manager, and notifications cannot arrive before then
        // either.
        self.ctx.plugins.manager = Some(manager);
        Ok(())
    }

    /// ReconcileMarketplaces: sync marketplace state.
    pub(super) async fn phase_reconcile_marketplaces(&self) -> Result<()> {
        let manager = plugin_manager_with_signing_key();
        let reconciler = codape_plugins::plugins::MarketplaceReconciler::with_auto_install_enabled(
            300,
            Self::plugin_auto_install_enabled(),
        );

        let marketplaces = Self::configured_marketplaces(&self.ctx.config.marketplaces);
        Self::register_marketplaces(&manager, &marketplaces);

        let install_dir = std::path::Path::new(&self.ctx.input.cwd).join(".codape/plugins");
        match reconciler.reconcile(&manager, Some(&install_dir)).await {
            Ok(report) => {
                if report.is_empty() {
                    tracing::debug!("marketplace reconciliation: no changes");
                } else {
                    tracing::info!(
                        "marketplaces reconciled: {} new, {} updated, {} removed",
                        report.new_count,
                        report.updated_count,
                        report.removed_count
                    );
                }
            }
            Err(e) => {
                tracing::warn!("marketplace reconciliation failed (failing open): {e}");
            }
        }

        Ok(())
    }

    /// InitMcp: initialize MCP server connections (non-blocking, fail-open).
    pub(super) async fn phase_init_mcp(&mut self) -> Result<()> {
        let settings = self.ctx.config.settings.clone().unwrap_or_default();
        // Starts with whatever the McpAuth tool persisted, so a server signed
        // into in an earlier session is authenticated in this one.
        let mut manager = codape_mcp::manager::McpManager::new_with_stored_credentials();

        // A `401 invalid_token` on a server that issued no refresh token is
        // recoverable only by signing in again. The CLI owns the interactive
        // session, so it installs the seam before any server starts: the same
        // McpAuth flow when a person is present, or an authorization-URL
        // hand-off in a headless run. `oauth_mut` is the setup-time hook that
        // does not require the manager to be shared yet.
        manager.oauth_mut().set_reauth_handler(Arc::new(
            codape_session::mcp_reauth::CliReauthHandler::new(
                !self.ctx.input.non_interactive,
                self.ctx.input.cwd.clone(),
            ),
        ));
        let manager = Arc::new(manager);

        // Notifications from a configured server must reach the plugin channel
        // layer, which the MCP crate cannot name. Install the router before any
        // server starts so a notification emitted early is not missed.
        if let Some(plugin_manager) = self.ctx.plugins.manager.clone() {
            manager.set_notification_router(Arc::new(PluginChannelRouter {
                manager: plugin_manager,
            }));
        }

        // A server may ask the person a question mid-tool-call. Install the
        // session's answerer before any server is spawned; the TUI attaches
        // its question channel when it starts, and a non-interactive session
        // declines rather than reading a stdin that is not a keyboard.
        let elicitation = SessionElicitationHandler::new(!self.ctx.input.non_interactive);
        manager.set_inbound_handler(elicitation.inbound());
        self.ctx.mcp.elicitation = Some(elicitation);

        let mut config_loaded = false;

        // Servers contributed by active plugins. Loaded first so the project
        // `.mcp.json` and settings can override a same-named server.
        if let Some(plugin_servers) = self
            .ctx
            .plugins
            .manager
            .as_ref()
            .and_then(|manager| manager.plugin_mcp_servers())
        {
            match serde_json::from_value::<codape_mcp::config::McpConfig>(plugin_servers) {
                Ok(config) if !config.is_empty() => {
                    tracing::info!(
                        "MCP config loaded: {} servers from plugins",
                        config.server_names().len()
                    );
                    manager.load_config(&config);
                    config_loaded = true;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!("MCP servers from plugins were not loaded: {error}");
                }
            }
        }

        // Servers defined inline in settings are the same shape as
        // `.mcp.json`: either the bare `{name: {...}}` map or wrapped in
        // `{"mcpServers": {...}}`. They are loaded first so the project file
        // below can override a same-named server. This used to only set
        // `config_loaded = true`, which reported MCP as ready while spawning
        // zero servers and warning no one.
        if let Some(ref mcp_servers) = settings.mcp_servers {
            match Self::parse_settings_mcp_servers(mcp_servers) {
                Ok(config) if !config.is_empty() => {
                    tracing::info!(
                        "MCP config loaded: {} servers from settings",
                        config.server_names().len()
                    );
                    manager.load_config(&config);
                    config_loaded = true;
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("MCP servers in settings were not loaded: {e}");
                }
            }
        }

        // Load from custom --mcp-config or default .mcp.json
        let mcp_path = self
            .ctx
            .mcp
            .config_path
            .clone()
            .unwrap_or_else(|| std::path::Path::new(&self.ctx.input.cwd).join(".mcp.json"));
        if mcp_path.exists() {
            match codape_mcp::config::McpConfig::load(&mcp_path) {
                Ok(config) => {
                    if !config.is_empty() {
                        manager.load_config(&config);
                        config_loaded = true;
                        tracing::info!(
                            "MCP config loaded: {} servers from {mcp_path:?}",
                            config.server_names().len()
                        );
                    }
                }
                Err(e) => {
                    if self.ctx.mcp.strict_config {
                        return Err(anyhow::anyhow!("strict MCP config validation failed: {e}"));
                    }
                    tracing::warn!("failed to load MCP config from {mcp_path:?}: {e}");
                }
            }
        } else if self.ctx.mcp.config_path.is_some() {
            tracing::warn!("custom MCP config not found: {mcp_path:?}");
        }

        if config_loaded {
            if self.ctx.mcp.debug {
                tracing::info!("MCP debug mode enabled");
            }
            // Spawn all registered MCP servers in the background
            manager.start_all().await;
            let running = manager.list_servers();
            tracing::info!("MCP servers started: {}", running.len());

            // Bridge MCP-discovered tools to skills
            for tool in manager.list_tool_info() {
                let qualified_name = tool.qualified_name();
                self.ctx
                    .mcp
                    .skills
                    .push(codape_plugins::skills::SkillMetadata {
                        name: qualified_name.clone(),
                        hooks: vec!["post-query".into()],
                        agent: Some(tool.server.clone()),
                        allowed_tools: vec![qualified_name],
                        description: tool.description,
                        enabled: true,
                    });
            }
            if !self.ctx.mcp.skills.is_empty() {
                tracing::info!(
                    "MCP skills bridged: {} tools registered as skills",
                    self.ctx.mcp.skills.len()
                );
            }

            self.ctx.mcp.ready = true;
            // Keep the connections alive: the REPL registers the discovered
            // tools into its registry, and they resolve their connection
            // through this manager at call time.
            self.ctx.mcp.manager = Some(Arc::clone(&manager));
            Self::subscribe_channels_for_mcp(&mut self.ctx, Some(Arc::clone(&manager)));
        } else {
            tracing::debug!("no MCP servers configured");
            Self::subscribe_channels_for_mcp(&mut self.ctx, None);
        }

        Ok(())
    }

    /// InitMemory: initialize memory subsystem (auto dream, team memory).
    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn phase_init_memory(&mut self) -> Result<()> {
        // Deliberately creates nothing. Every writer under `<cwd>/.codape`
        // makes its own directory on first write — the transcript store, the
        // session index, and the memory stores all `mkdir -p` before they
        // open a file — so doing it here bought nothing except that *every*
        // invocation, `codape update` and `--help` included, left a `.codape/`
        // in the working directory. In a repository that shows up as `?? .codape/`
        // in the next session's working-tree snapshot.
        let memory_dir = std::path::Path::new(&self.ctx.input.cwd).join(".codape");
        tracing::info!("memory subsystem initialized at {memory_dir:?}");
        self.ctx.state.memory_ready = true;
        Ok(())
    }

    /// InitRemoteServices: initialize remote service connections.
    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn phase_init_remote_services(&mut self) -> Result<()> {
        // Bridge transport initialization — best-effort, failures don't block startup
        if let Ok(bridge_url) = std::env::var("CODAPE_BRIDGE_URL")
            && !bridge_url.is_empty()
        {
            let factory = codape_bridge::transport::default_factory();
            tracing::info!(
                "bridge transport initialized: url={bridge_url}, transports={:?}",
                factory.registered_types()
            );
            self.ctx.state.remote_services_ready = true;
            return Ok(());
        }

        tracing::debug!("no remote services configured");
        self.ctx.state.remote_services_ready = true;
        Ok(())
    }

    /// Ready: final verification that all critical subsystems are up.
    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn phase_ready(&self) -> Result<()> {
        tracing::info!(
            "startup complete: cwd={}, model={}, mcp={}, memory={}, remote={}",
            self.ctx.input.cwd,
            self.ctx
                .model
                .current
                .as_ref()
                .map_or("default", |m| m.0.as_str()),
            self.ctx.mcp.ready,
            self.ctx.state.memory_ready,
            self.ctx.state.remote_services_ready,
        );
        Ok(())
    }

    /// The project-local settings file read after the project file.
    ///
    /// `/init` writes this path. It is not searched in ancestors: local
    /// settings belong to the directory the session was started in.
    pub(super) fn local_config_path(cwd: &str) -> std::path::PathBuf {
        std::path::Path::new(cwd).join(".codape/settings.local.json")
    }

    /// [`Self::find_project_config`] with the user's file and the stop
    /// boundaries passed in, so the rule can be tested without touching a real
    /// config home or the process environment.
    pub(super) fn find_project_config_bounded(
        cwd: &str,
        user_file: &std::path::Path,
        boundaries: &[std::path::PathBuf],
    ) -> Option<std::path::PathBuf> {
        let mut current = std::path::Path::new(cwd);
        loop {
            let candidate = current.join(".codape/settings.json");
            if candidate.exists() && candidate != user_file {
                return Some(candidate);
            }
            if boundaries.contains(&current.to_path_buf()) {
                break;
            }
            match current.parent() {
                Some(parent) => current = parent,
                None => break,
            }
        }
        None
    }
}
