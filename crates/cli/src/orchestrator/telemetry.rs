//! Telemetry methods on the orchestrator: uploader, consent, channel configuration.

use anyhow::Result;
use codape_config::Settings;
#[cfg(feature = "enterprise")]
use codape_config::config_home;
#[cfg(feature = "enterprise")]
use codape_config::{
    LoadingBarrier, RemoteManagedSettings, RemoteManagedSettingsClient, RemoteSettingsManager,
};
use std::io::IsTerminal;

use super::StartupOrchestrator;
use super::telemetry_guards::TelemetryUploaderGuard;

impl StartupOrchestrator {
    /// Start the uploader task when telemetry produced one.
    ///
    /// `TelemetryHandle::new` returns `None` for an opted-out configuration, so
    /// a disabled session has no task to start.
    pub(super) fn spawn_telemetry_uploader(
        uploader: Option<codape_telemetry::TelemetryUploader>,
    ) -> Option<TelemetryUploaderGuard> {
        uploader.map(TelemetryUploaderGuard::spawn)
    }

    /// Build export-channel configuration from resolved settings, falling back
    /// to the environment for values the settings file does not set.
    pub(super) fn telemetry_channels(settings: &Settings) -> codape_telemetry::ChannelConfig {
        Self::apply_telemetry_channel_settings(
            codape_telemetry::ChannelConfig::from_env(),
            settings,
        )
    }

    /// Pure settings overlay for [`Self::telemetry_channels`].
    pub(super) fn apply_telemetry_channel_settings(
        mut channels: codape_telemetry::ChannelConfig,
        settings: &Settings,
    ) -> codape_telemetry::ChannelConfig {
        if let Some(telemetry) = &settings.telemetry {
            let set = |slot: &mut Option<String>, value: &Option<String>| {
                if let Some(value) = value.as_ref().map(|v| v.trim()).filter(|v| !v.is_empty()) {
                    *slot = Some(value.to_string());
                }
            };
            set(&mut channels.otlp_endpoint, &telemetry.otlp_endpoint);
            if let Some(headers) = telemetry
                .otlp_headers
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                channels.otlp_headers = codape_telemetry::parse_otlp_headers(Some(headers));
            }
            set(&mut channels.datadog_api_key, &telemetry.datadog_api_key);
            set(&mut channels.datadog_endpoint, &telemetry.datadog_endpoint);
            if let Some(site) = telemetry
                .datadog_site
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                channels.datadog_site = site.to_string();
            }
        }
        // Channels are constructed only for an opted-in session, and the
        // source policy has already dropped repository-controlled opt-ins.
        channels.enabled = true;
        channels
    }

    /// Initialize the telemetry subsystem using resolved settings.
    pub(super) fn init_telemetry(
        settings: &Settings,
    ) -> Option<(
        codape_telemetry::TelemetryHandle,
        Option<codape_telemetry::TelemetryUploader>,
    )> {
        let config_home = codape_config::config_home();
        let db_path = config_home.join("telemetry.db");
        let pending_dir = config_home.join("crashes").join("pending");

        let store = match codape_telemetry::TelemetryStore::open(&db_path) {
            Ok(store) => store,
            Err(e) => {
                tracing::warn!("failed to open telemetry store: {e}");
                return None;
            }
        };

        // Ingest crash reports from previous panics
        let crash_reporter = codape_telemetry::CrashReporter::new(pending_dir);
        match crash_reporter.ingest_pending(&store) {
            Ok(count) => {
                if count > 0 {
                    tracing::info!("ingested {count} pending crash reports");
                }
            }
            Err(e) => tracing::warn!("failed to ingest pending crashes: {e}"),
        }

        // Build TelemetryConfig from the settings sub-config. An opted-in
        // session with no sub-config still gets a working uploader with the
        // built-in defaults; otherwise `telemetry_enabled = true` would only
        // write to the local database.
        let telemetry_config = Some(Self::telemetry_config_from_settings(settings));

        // `TelemetryUploader::new` derives channels from the environment; the
        // settings file is the host's own configuration and must be able to
        // supply (or override) OTLP/Datadog values too.
        let channels = Self::telemetry_channels(settings);
        let has_endpoint = settings
            .telemetry
            .as_ref()
            .and_then(|telemetry| telemetry.endpoint.as_deref())
            .is_some_and(|endpoint| !endpoint.trim().is_empty());
        let has_destination = has_endpoint || channels.has_destination();
        let (handle, uploader) = codape_telemetry::TelemetryHandle::new(&store, telemetry_config);
        let uploader = uploader.map(|uploader| uploader.with_channels(channels));
        // Opting in without a destination keeps the data local instead of
        // posting to an endpoint the project does not operate.
        let uploader = if has_destination {
            uploader
        } else {
            tracing::info!(
                "telemetry is enabled but no endpoint is configured; recording locally only"
            );
            None
        };
        Some((handle, uploader))
    }

    /// Prompt the user for telemetry consent on first run.
    ///
    /// Returns `Some(true/false)` if the user answered, or `None` if
    /// stdin is not interactive or the prompt failed.
    pub(super) fn prompt_telemetry_consent() -> Option<bool> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        eprintln!();
        eprintln!("Help improve Codape by sending anonymous usage data?");
        eprintln!("  - No PII is collected");
        eprintln!(
            "  - Events are stored locally; they are uploaded only if you configure an endpoint"
        );
        eprintln!("  - You can change this anytime in ~/.codape/settings.json");
        eprint!("Enable telemetry? [Y/n]: ");

        let mut input = String::new();
        if std::io::stdin().read_line(&mut input).is_err() {
            return None;
        }
        let trimmed = input.trim().to_lowercase();
        let choice = trimmed.is_empty() || trimmed.starts_with('y');
        Some(choice)
    }

    /// Record the telemetry decision, and nothing else.
    ///
    /// The consent gate runs before any settings file exists, so this is what
    /// creates one. It writes the one field it is answering for: a resolved
    /// `Settings` snapshot would carry in defaults and project values the
    /// person never chose.
    pub(super) fn write_telemetry_consent(
        path: &std::path::Path,
        enabled: bool,
    ) -> Result<(), std::io::Error> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let document = serde_json::json!({
            "config_version": codape_config::settings::CURRENT_SCHEMA_VERSION,
            "telemetry_enabled": enabled,
        });
        let json = serde_json::to_string_pretty(&document).unwrap_or_default();
        std::fs::write(path, json)
    }

    /// The telemetry configuration this session's uploader is built from.
    ///
    /// A pure function of the settings so the seam can be tested: the strict
    /// flag it carries is what makes the uploader redact, and a test that
    /// builds the uploader from this value exercises the same path a session
    /// does.
    pub(super) fn telemetry_config_from_settings(
        settings: &Settings,
    ) -> codape_telemetry::TelemetryConfig {
        // The telemetry credential is the telemetry endpoint's credential:
        // `telemetry.api_key`, or `CODAPE_TELEMETRY_API_KEY` in the
        // environment. The model provider's key used to ride along as the
        // Bearer on every upload — the endpoint settings then decided who
        // received the user's provider credential.
        let api_key = settings
            .telemetry
            .as_ref()
            .and_then(|t| t.api_key.clone())
            .or_else(|| std::env::var("CODAPE_TELEMETRY_API_KEY").ok());
        let defaults = codape_telemetry::TelemetryConfig::default();
        let t = settings.telemetry.as_ref();
        codape_telemetry::TelemetryConfig {
            // No destination ships with the project: an opted-in session with
            // no endpoint configured records locally only.
            endpoint: t.and_then(|t| t.endpoint.clone()).unwrap_or_default(),
            crash_endpoint: t.and_then(|t| t.crash_endpoint.clone()),
            api_key,
            batch_size: t.and_then(|t| t.batch_size).unwrap_or(defaults.batch_size),
            upload_interval_secs: t
                .and_then(|t| t.upload_interval_secs)
                .unwrap_or(defaults.upload_interval_secs),
            enabled: true,
            sample_rate: t
                .and_then(|t| t.sample_rate)
                .unwrap_or(defaults.sample_rate),
            pinned_cert_pem: t.and_then(|t| t.pinned_cert_pem.clone()),
            // Settings are a second trigger for the strict mode; the uploader
            // ORs this with `CODAPE_HIPAA`, so neither source can turn the
            // stricter redaction off.
            strict: t.and_then(|t| t.strict).unwrap_or(false),
        }
    }

    /// The redaction modes the uploader would resolve for this session.
    ///
    /// `strict` is the OR of the settings key and `CODAPE_HIPAA`, exactly as
    /// `TelemetryUploader::new` resolves it, so `telemetry preview-crash`
    /// prints the same payload a real upload would. `verbose` comes from
    /// `CODAPE_CRASH_VERBOSE` and is ignored in strict mode.
    pub(super) fn telemetry_redaction_modes(&self) -> (bool, bool) {
        let settings_strict = self
            .plugin_host_config_service()
            .resolve()
            .ok()
            .and_then(|settings| settings.telemetry)
            .and_then(|telemetry| telemetry.strict)
            .unwrap_or(false);
        (
            codape_telemetry::crash_verbose(),
            settings_strict || codape_telemetry::hipaa_enabled(),
        )
    }
}
