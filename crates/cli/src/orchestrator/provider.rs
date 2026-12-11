//! Model and provider plumbing: effort validation, API client construction, provider settings.

#[cfg(feature = "enterprise")]
use codape_config::{
    LoadingBarrier, RemoteManagedSettings, RemoteManagedSettingsClient, RemoteSettingsManager,
};
use codape_core::query_profiles::ModelProfile;
use codape_core::types::ModelId;

use super::StartupOrchestrator;

impl StartupOrchestrator {
    /// Get the API key override from settings if set.
    pub(super) fn api_key_from_settings(&self) -> Option<&str> {
        self.ctx
            .config
            .settings
            .as_ref()
            .and_then(|s| s.api_key.as_deref())
    }

    /// Provider endpoint overrides from settings (user/managed layers only).
    pub(super) fn provider_settings(&self) -> Option<&codape_config::ProviderSettings> {
        self.ctx
            .config
            .settings
            .as_ref()
            .and_then(|settings| settings.provider.as_ref())
    }

    /// The resolved `prompt_caching` setting, if the user set one.
    ///
    /// `CODAPE_PROMPT_CACHING` is applied by the core client on top of this.
    pub(super) fn prompt_caching_from_settings(&self) -> Option<bool> {
        self.ctx
            .config
            .settings
            .as_ref()
            .and_then(|settings| settings.prompt_caching)
    }

    /// Apply the user `env` block to this process.
    ///
    /// Settings resolution strips `env` from the project and project-local
    /// layers, so only the user and a checksum-verified managed file can reach
    /// this method. The block is applied once at startup, before the model
    /// resolver, provider construction, feature flags and telemetry channels
    /// read the environment.
    #[allow(unsafe_code)] // `set_var` is unsafe in edition 2024; applied once at startup.
    pub(super) fn apply_settings_env(settings: &codape_config::Settings) {
        let Some(env) = settings.env.as_ref() else {
            return;
        };
        for (key, value) in env {
            // SAFETY: edition 2024 makes `set_var` unsafe because a concurrent
            // reader could observe the mutation. Startup applies the block in
            // one place, before the readers listed above run; the threads that
            // already exist (the runtime's I/O drivers and the plugin monitor
            // supervisor) do not consult these keys. This is the same trade-off
            // a Claude-compatible `env` block makes.
            unsafe { std::env::set_var(key, value) };
        }
    }

    /// Choose the session model from an explicitly configured one and
    /// `fast_mode`.
    ///
    /// Precedence: an explicit model always wins — `--model`,
    /// `CODAPE_MODEL`/`ANTHROPIC_MODEL`/`OPENAI_MODEL`, or a settings `model`
    /// value. `fast_mode`
    /// only changes the default used when nothing else chose one: on, the
    /// session resolves through [`ModelProfile::Lightweight`] (haiku,
    /// overridable via `CODAPE_LIGHTWEIGHT_MODEL`); off, it is
    /// [`ModelId::sonnet`].
    pub(super) fn resolve_session_model(explicit: Option<ModelId>, fast_mode: bool) -> ModelId {
        explicit.unwrap_or_else(|| {
            if fast_mode {
                ModelProfile::Lightweight.resolve_runtime()
            } else {
                ModelId::sonnet()
            }
        })
    }
}
