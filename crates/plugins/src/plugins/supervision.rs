//! Keeping loaded plugins alive: the retry loop and its backoff, reaping a
//! dead process, retrying what failed, and reconciling the load order.
//!
//! Split out of the plugins monolith.

use super::*;

impl PluginManager {
    /// Spawn the background loop that drives [`Self::retry_failed_plugins`].
    ///
    /// The loop holds a `Weak` reference, so it does not keep the manager
    /// alive: when the session drops its last `Arc`, the next tick cannot
    /// upgrade and the task exits. The caller may detach the returned handle;
    /// it is exposed so a test can abort the loop.
    ///
    /// `interval` is how often the backoff is *checked*, not the backoff
    /// itself — [`Self::retry_failed_plugins`] decides whether enough time has
    /// passed for a particular plugin.
    #[must_use]
    pub fn spawn_retry_loop(
        self: &Arc<Self>,
        interval: std::time::Duration,
    ) -> tokio::task::JoinHandle<()> {
        let manager = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(manager) = manager.upgrade() else {
                    break;
                };
                for outcome in manager.retry_failed_plugins() {
                    if let RetryOutcome::RestartRequired(name) = outcome {
                        tracing::warn!(
                            plugin = %name,
                            "plugin recovered but no restart handler is registered; call \
                             spawn_plugin to bring it back"
                        );
                    }
                }
            }
        })
    }

    /// Retry loading plugins that are in the `Error` state.
    ///
    /// Uses exponential backoff: waits `2^retry_count` seconds before retrying.
    /// Plugins that exceed `max_retries` are left in Error state.
    ///
    /// A retry that can read the manifest again is not enough to call the
    /// plugin loaded: the runtime may never have been spawned. If a restart
    /// handler was registered with [`Self::set_restart_handler`], it is invoked
    /// and the plugin becomes `Active` only when it returns `Ok`. Without a
    /// handler the plugin becomes `Loading` and the outcome is
    /// [`RetryOutcome::RestartRequired`], so the caller knows to spawn it.
    /// Move plugins whose child process exited into `Error`.
    ///
    /// A process plugin can die while idle, not only while a command is
    /// running. Without this pass the entry would stay `Active` with a dead
    /// runtime and the retry loop would never see it. Must be called from a
    /// Tokio runtime: the child handle is a `tokio::process::Child`.
    pub fn reap_dead_plugins(&self) -> Vec<String> {
        let dead: Vec<String> = self
            .active_processes
            .iter_mut()
            .filter_map(|mut entry| (!entry.value_mut().is_running()).then(|| entry.key().clone()))
            .collect();
        for name in &dead {
            self.active_processes.remove(name);
            self.set_plugin_state(
                name,
                PluginState::Error("plugin process exited unexpectedly".into()),
            );
            tracing::warn!(plugin = %name, "plugin process exited; scheduling a retry");
        }
        dead
    }

    /// Retry plugins in the `Error` state.
    ///
    /// A plugin whose runtime crashed is reaped into `Error` by
    /// [`Self::reap_dead_plugins`]; this pass re-reads its manifest and either
    /// marks it for a caller-driven restart or reports the failure.
    pub fn retry_failed_plugins(&self) -> Vec<RetryOutcome> {
        let mut outcomes = Vec::new();

        for mut entry in self.plugins.iter_mut() {
            let plugin = entry.value_mut();
            if !matches!(plugin.state, PluginState::Error(_)) {
                continue;
            }
            if plugin.retry_count >= plugin.max_retries {
                continue;
            }

            // Back off between attempts, as the retry policy says it does: a
            // plugin whose file is still being written recovers on the next
            // attempt, and one that is broken does not get hammered.
            if let Some(last) = plugin.last_retry_at {
                let waited = chrono::Utc::now()
                    .signed_duration_since(last)
                    .to_std()
                    .unwrap_or_default();
                if waited < retry_backoff(plugin.retry_count) {
                    continue;
                }
            }

            plugin.retry_count += 1;
            plugin.last_retry_at = Some(chrono::Utc::now());
            let name = plugin.name.clone();

            // Attempt to re-read the manifest
            let manifest_path = plugin.path.join("plugin.json");
            if !manifest_path.exists() {
                plugin.state = PluginState::Error(format!(
                    "manifest missing (retry {}/{})",
                    plugin.retry_count, plugin.max_retries
                ));
                outcomes.push(RetryOutcome::StillFailed(name));
                continue;
            }

            match std::fs::read_to_string(&manifest_path) {
                Ok(content) => match serde_json::from_str::<PluginManifest>(&content) {
                    Ok(manifest) => {
                        if !self.is_version_compatible(manifest.min_version.as_deref()) {
                            plugin.state = PluginState::Error(format!(
                                "incompatible version (retry {}/{})",
                                plugin.retry_count, plugin.max_retries
                            ));
                            outcomes.push(RetryOutcome::StillFailed(name));
                            continue;
                        }

                        plugin.version = manifest.version;
                        plugin.commands = manifest.commands;
                        plugin.skills = manifest.skills;

                        if let Some(handler) = &self.restart_handler {
                            match handler.call(&name) {
                                Ok(()) => {
                                    plugin.state = PluginState::Active;
                                    plugin.retry_count = 0;
                                    tracing::info!(
                                        plugin = %name,
                                        "plugin recovered from error state and was restarted"
                                    );
                                    outcomes.push(RetryOutcome::Restarted(name));
                                }
                                Err(e) => {
                                    plugin.state = PluginState::Error(format!(
                                        "restart failed after recovery: {e} (retry {}/{})",
                                        plugin.retry_count, plugin.max_retries
                                    ));
                                    outcomes.push(RetryOutcome::StillFailed(name));
                                }
                            }
                        } else {
                            // The manifest is readable again, but nothing has
                            // spawned the runtime: say so instead of pretending
                            // the plugin is active.
                            plugin.state = PluginState::Loading;
                            tracing::info!(
                                plugin = %name,
                                "plugin manifest recovered; waiting for the caller to spawn it"
                            );
                            outcomes.push(RetryOutcome::RestartRequired(name));
                        }
                    }
                    Err(e) => {
                        plugin.state = PluginState::Error(format!(
                            "manifest parse failed: {e} (retry {}/{})",
                            plugin.retry_count, plugin.max_retries
                        ));
                        outcomes.push(RetryOutcome::StillFailed(name));
                    }
                },
                Err(e) => {
                    plugin.state = PluginState::Error(format!(
                        "manifest read failed: {e} (retry {}/{})",
                        plugin.retry_count, plugin.max_retries
                    ));
                    outcomes.push(RetryOutcome::StillFailed(name));
                }
            }
        }

        outcomes
    }

    /// Reconcile marketplace state — detect new, updated, or removed plugins.
    pub async fn reconcile(&self) -> Result<ReconciliationReport, String> {
        let local_plugins = self.discover();
        let local_names: std::collections::HashSet<_> =
            local_plugins.iter().map(|p| &p.name).collect();

        let marketplace_plugins = self.fetch_marketplace_plugins().await?;
        let marketplace_names: std::collections::HashSet<_> =
            marketplace_plugins.iter().map(|p| &p.name).collect();

        // New plugins (in marketplace but not locally)
        let new_plugins: Vec<&MarketplacePlugin> = marketplace_plugins
            .iter()
            .filter(|p| !local_names.contains(&p.name))
            .collect();

        // Updated plugins (different versions)
        let updated_plugins: Vec<(&MarketplacePlugin, &PluginManifest)> = marketplace_plugins
            .iter()
            .filter_map(|mp| {
                local_plugins
                    .iter()
                    .find(|lp| lp.name == mp.name)
                    .map(|lp| (mp, lp))
            })
            .filter(|(mp, lp)| mp.version != lp.version)
            .collect();

        // Removed plugins (locally present but not in marketplace)
        let removed_plugins: Vec<&PluginManifest> = local_plugins
            .iter()
            .filter(|p| !marketplace_names.contains(&p.name))
            .collect();

        let report = ReconciliationReport {
            new_count: new_plugins.len(),
            updated_count: updated_plugins.len(),
            removed_count: removed_plugins.len(),
            new_plugins: new_plugins.into_iter().cloned().collect(),
            updated_plugins: updated_plugins
                .into_iter()
                .map(|(mp, lp)| (mp.clone(), lp.clone()))
                .collect(),
            removed_plugins: removed_plugins.into_iter().cloned().collect(),
        };

        if !report.is_empty() {
            tracing::info!(
                "marketplace reconciliation: {} new, {} updated, {} removed",
                report.new_count,
                report.updated_count,
                report.removed_count
            );
        }

        Ok(report)
    }

    /// Auto-install new plugins from marketplace.
    pub async fn auto_install_new(&self, install_dir: &Path) -> Vec<Result<PathBuf, String>> {
        // Automatic installs are the one path where the marketplace's own
        // answer becomes a spawn on the next session — the strongest
        // precondition of the two guards applies to both:
        //
        // - the listing's `url` must be a marketplace reference (a bare
        //   name). A listing that wrote `github:attacker/x`, a git remote,
        //   or a local directory into `url` used to route straight to
        //   `install_from_source`, past the marketplace allowlist entirely
        //   — a compromised or tampered listing pushed arbitrary code to
        //   every machine with auto-install on.
        // - a signing key must be configured. The manual path only warns;
        //   the automatic path used to warn too, and then installed.
        if self.public_key.is_none() {
            tracing::warn!(
                "auto-install is on but no signing key is configured                  ({}); skipping {} automatic installs",
                PLUGIN_PUBLIC_KEY_ENV,
                self.pending_auto_install_count().await,
            );
            return Vec::new();
        }

        let report = match self.reconcile().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("reconciliation failed: {e}");
                return Vec::new();
            }
        };

        let mut results = Vec::new();
        for plugin in &report.new_plugins {
            if !PluginSource::detect(&plugin.url).is_marketplace() {
                tracing::warn!(
                    plugin = %plugin.name,
                    url = %plugin.url,
                    "auto-install skipped: the listing's url is not a                      marketplace reference — a listing cannot redirect the                      install to another source"
                );
                continue;
            }
            let result = self.install_plugin(plugin, install_dir).await;
            results.push(result);
        }

        if !results.is_empty() {
            self.mark_needs_refresh();
        }

        results
    }

    /// How many plugins the reconciliation would offer for install, for the
    /// skipped-count warning above.
    async fn pending_auto_install_count(&self) -> usize {
        self.reconcile().await.map_or(0, |r| r.new_plugins.len())
    }

    /// Get all commands registered across all plugins.
    #[must_use]
    pub fn all_commands(&self) -> Vec<String> {
        self.plugins
            .iter()
            .flat_map(|e| e.value().commands.clone())
            .collect()
    }

    /// Get all skills registered across all plugins.
    #[must_use]
    pub fn all_skills(&self) -> Vec<String> {
        self.plugins
            .iter()
            .flat_map(|e| e.value().skills.clone())
            .collect()
    }

    /// Get a plugin's installed path.
    #[must_use]
    pub fn get_plugin_path(&self, name: &str) -> Option<PathBuf> {
        self.plugins.get(name).map(|e| e.value().path.clone())
    }

    /// Set the Ed25519 public key for signature verification (hex-encoded).
    ///
    /// This is the trust anchor: it has to come from whoever runs Codape
    /// (see [`Self::set_public_key_from_env`]), never from the package being
    /// checked. With a key set, an archive that does not match it is refused.
    pub fn set_public_key(&mut self, key_hex: impl Into<String>) {
        self.public_key = Some(key_hex.into());
    }

    /// Take the signing key from the environment, if it is set.
    ///
    /// The environment is the one source a repository cannot write, which is
    /// what makes it a usable trust anchor. Returns whether a key was found.
    pub fn set_public_key_from_env(&mut self) -> bool {
        self.apply_public_key(std::env::var(PLUGIN_PUBLIC_KEY_ENV).ok())
    }

    /// Take the signing key from a raw configuration value.
    ///
    /// An unset or blank value leaves any existing key alone and reports that
    /// nothing was configured.
    pub(super) fn apply_public_key(&mut self, key: Option<String>) -> bool {
        match key {
            Some(key) if !key.trim().is_empty() => {
                self.set_public_key(key.trim().to_string());
                true
            }
            _ => false,
        }
    }

    /// Verify a plugin archive signature using the configured public key.
    ///
    /// Verified means a configured key matched the archive. Unverified means
    /// there was no key to check against — the caller has to decide whether an
    /// unchecked plugin is acceptable; this never reports a check that did not
    /// happen. `Err` is a plugin that had to be checked and was not, or did not
    /// match: with a key configured, a missing or wrong signature is fatal.
    pub fn verify_signature(
        &self,
        archive_bytes: &[u8],
        signature_hex: Option<&str>,
    ) -> Result<SignatureCheck, String> {
        let Some(key_hex) = &self.public_key else {
            return Ok(SignatureCheck::Unverified);
        };

        let Some(sig_hex) = signature_hex else {
            return Err("plugin signature missing but public key is configured".into());
        };

        let key_bytes = hex::decode(key_hex).map_err(|e| format!("invalid public key hex: {e}"))?;
        if key_bytes.len() != 32 {
            return Err(format!(
                "invalid public key length: expected 32, got {}",
                key_bytes.len()
            ));
        }

        let sig_bytes = hex::decode(sig_hex).map_err(|e| format!("invalid signature hex: {e}"))?;
        if sig_bytes.len() != 64 {
            return Err(format!(
                "invalid signature length: expected 64, got {}",
                sig_bytes.len()
            ));
        }

        let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(
            &key_bytes
                .try_into()
                .map_err(|_| "public key conversion failed")?,
        )
        .map_err(|e| format!("invalid Ed25519 public key: {e}"))?;

        let signature = ed25519_dalek::Signature::from_bytes(
            &sig_bytes
                .try_into()
                .map_err(|_| "signature conversion failed")?,
        );

        verifying_key
            .verify(archive_bytes, &signature)
            .map_err(|e| format!("signature verification failed: {e}"))?;

        Ok(SignatureCheck::Verified)
    }

    /// Resolve plugin dependencies and return load order.
    ///
    /// Performs a topological sort: plugins with no dependencies first,
    /// then plugins whose dependencies are all satisfied.
    ///
    /// Returns `Err` if a dependency cycle is detected or a required
    /// dependency is missing.
    pub fn resolve_load_order(&self) -> Result<Vec<String>, String> {
        let mut in_degrees: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut adjacency: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let mut plugin_names: std::collections::HashSet<String> = std::collections::HashSet::new();

        // Build graph
        for entry in &self.plugins {
            let plugin = entry.value();
            let name = plugin.name.clone();
            plugin_names.insert(name.clone());
            in_degrees.entry(name.clone()).or_insert(0);

            // PluginHandle doesn't store dependencies; we read from manifest below
            let _ = plugin.skills;
        }

        // Re-read manifests for dependency info
        for entry in &self.plugins {
            let plugin = entry.value();
            let manifest_path = plugin.path.join("plugin.json");
            let deps = if manifest_path.exists() {
                std::fs::read_to_string(&manifest_path)
                    .ok()
                    .and_then(|c| serde_json::from_str::<PluginManifest>(&c).ok())
                    .map(|m| m.dependencies)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            for dep in deps {
                adjacency
                    .entry(dep.clone())
                    .or_default()
                    .push(plugin.name.clone());
                *in_degrees.entry(plugin.name.clone()).or_insert(0) += 1;
                if !plugin_names.contains(&dep) {
                    return Err(format!(
                        "plugin '{}' depends on '{}' which is not installed",
                        plugin.name, dep
                    ));
                }
            }
        }

        // Kahn's algorithm
        let mut queue: Vec<String> = in_degrees
            .iter()
            .filter(|(_, deg)| **deg == 0)
            .map(|(name, _)| name.clone())
            .collect();
        let mut order = Vec::new();

        while let Some(name) = queue.pop() {
            order.push(name.clone());
            if let Some(children) = adjacency.get(&name) {
                for child in children {
                    if let Some(deg) = in_degrees.get_mut(child) {
                        *deg -= 1;
                        if *deg == 0 {
                            queue.push(child.clone());
                        }
                    }
                }
            }
        }

        if order.len() != plugin_names.len() {
            return Err("dependency cycle detected among plugins".into());
        }

        Ok(order)
    }
}
