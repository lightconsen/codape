//! The marketplace reconciliation types: the report a pass produces, and the
//! reconciler that drives one.
//!
//! Split out of the plugins monolith.

use super::*;

/// Report of marketplace reconciliation.
#[derive(Debug, Clone)]
pub struct ReconciliationReport {
    /// Number of new plugins available.
    pub new_count: usize,
    /// Number of plugins with updates available.
    pub updated_count: usize,
    /// Number of plugins no longer in marketplace.
    pub removed_count: usize,
    /// New plugin listings.
    pub new_plugins: Vec<MarketplacePlugin>,
    /// Updated plugins (marketplace version, local version).
    pub updated_plugins: Vec<(MarketplacePlugin, PluginManifest)>,
    /// Removed plugin manifests.
    pub removed_plugins: Vec<PluginManifest>,
}

impl ReconciliationReport {
    /// Check if the report has any changes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.new_count == 0 && self.updated_count == 0 && self.removed_count == 0
    }
}

/// Perform background marketplace reconciliation.
#[derive(Debug)]
pub struct MarketplaceReconciler {
    /// How often to reconcile (in seconds).
    pub interval_secs: u64,
    /// Whether auto-install is enabled.
    ///
    /// Prefer [`MarketplaceReconciler::with_auto_install_enabled`] and
    /// [`MarketplaceReconciler::auto_install_enabled`] over touching this
    /// field directly.
    pub auto_install: bool,
}

impl MarketplaceReconciler {
    /// Create a new reconciler with auto-install **off**.
    ///
    /// Auto-install is opt-in because it changes the machine without the user
    /// asking. A host that wants it (for example the CLI, when a settings or
    /// environment switch is set) should build the reconciler with
    /// [`Self::with_auto_install_enabled`] instead of calling this and mutating
    /// the public field:
    ///
    /// ```
    /// # use codape_plugins::plugins::MarketplaceReconciler;
    /// let enabled_by_user = std::env::var("CODAPE_PLUGIN_AUTO_INSTALL").is_ok();
    /// let reconciler =
    ///     MarketplaceReconciler::with_auto_install_enabled(300, enabled_by_user);
    /// assert_eq!(reconciler.auto_install_enabled(), enabled_by_user);
    /// ```
    #[must_use]
    pub const fn new(interval_secs: u64) -> Self {
        Self {
            interval_secs,
            auto_install: false,
        }
    }

    /// Create a new reconciler with auto-install set explicitly.
    ///
    /// `enabled` is normally the value of the host's own switch — a settings
    /// key or an environment variable — so the decision is visible at the call
    /// site. With it off, [`Self::reconcile`] only reports new marketplace
    /// listings; with it on and an install directory, it also installs each
    /// new listing.
    #[must_use]
    pub const fn with_auto_install_enabled(interval_secs: u64, enabled: bool) -> Self {
        Self {
            interval_secs,
            auto_install: enabled,
        }
    }

    /// Create a new reconciler with auto-install enabled.
    ///
    /// Shorthand for [`Self::with_auto_install_enabled`] with `enabled: true`.
    #[must_use]
    pub const fn with_auto_install(interval_secs: u64) -> Self {
        Self::with_auto_install_enabled(interval_secs, true)
    }

    /// Whether reconciliation installs newly listed marketplace plugins.
    #[must_use]
    pub const fn auto_install_enabled(&self) -> bool {
        self.auto_install
    }

    /// Run one reconciliation cycle.
    ///
    /// New listings are installed only when [`Self::auto_install_enabled`] is
    /// true **and** an install directory was supplied; otherwise the report is
    /// returned without touching the filesystem.
    pub async fn reconcile(
        &self,
        manager: &PluginManager,
        install_dir: Option<&PathBuf>,
    ) -> Result<ReconciliationReport, String> {
        let report = manager.reconcile().await?;

        if self.auto_install
            && let Some(dir) = install_dir
        {
            let results = manager.auto_install_new(dir).await;
            let installed = results.iter().filter(|r| r.is_ok()).count();
            let failed = results.iter().filter(|r| r.is_err()).count();

            if installed > 0 {
                tracing::info!("auto-installed {} plugins, {} failed", installed, failed);
            }
        }

        Ok(report)
    }
}
