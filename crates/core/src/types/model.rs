//! Model identity tables: context windows, max-output ceilings, learned
//! token ratios, and the resolver that merges env overrides, client-data
//! files, and the built-in table into one answer per model.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Context window for Claude model families.
///
/// Kept at 200k deliberately: it is the conservative floor across the Claude
/// family, including older and gateway-provided variants. The 1M families —
/// Fable, Mythos, Opus 5.x, Sonnet 5.x, Haiku 5.5, Opus 4.7/4.8, Opus 4.6 and
/// Sonnet 4.6 — are listed explicitly in [`MODEL_CONTEXT_WINDOWS`] ahead of
/// this prefix so they resolve to their documented window instead of the
/// family floor. Anything older, or an unrecognised gateway alias, keeps 200k.
pub const CLAUDE_CONTEXT_WINDOW: usize = 200_000;

/// The context window of a Claude model that documents 1M tokens.
///
/// Long-context requests are billed at standard pricing on these models, so
/// this is a real window rather than a paid upgrade.
pub const CLAUDE_LONG_CONTEXT_WINDOW: usize = 1_000_000;

/// Conservative window assumed for models we cannot identify.
///
/// Chosen so that an unknown model compacts early instead of overflowing: a
/// wrong guess that is too small costs some context, a wrong guess that is too
/// large loses the conversation.
pub const UNKNOWN_CONTEXT_WINDOW: usize = 32_000;

/// Global environment variable overriding the context window for every model.
pub const CONTEXT_WINDOW_ENV: &str = "CODAPE_CONTEXT_WINDOW";

/// Prefix for per-model context-window environment variables.
///
/// The model name is upper-cased and every non-alphanumeric character is
/// replaced with `_`, e.g. `claude-sonnet-4-6` becomes
/// `CODAPE_CONTEXT_WINDOW_CLAUDE_SONNET_4_6`.
pub const CONTEXT_WINDOW_MODEL_ENV_PREFIX: &str = "CODAPE_CONTEXT_WINDOW_";

/// File name, relative to the Codape config home, for client-data overrides.
pub const CONTEXT_WINDOW_CLIENT_DATA_FILE: &str = "context_windows.json";

/// File name, relative to the Codape config home, for learned token ratios.
pub const TOKEN_RATIO_CLIENT_DATA_FILE: &str = "token_ratios.json";

/// Smallest heuristically estimated request worth learning a ratio from.
///
/// Tiny requests are dominated by the fixed scaffolding and by rounding, so
/// their ratio says more about the prompt template than about the payload.
pub const MIN_RATIO_SAMPLE_HEURISTIC: usize = 2_000;

/// Smallest provider count worth learning a ratio from.
pub const MIN_RATIO_SAMPLE_PROVIDER: usize = 1_000;

/// Lower end of the accepted ratio band, as a divisor.
///
/// The heuristic counts `chars / 4`; no real tokenizer is four times denser
/// than that on ordinary payloads, and a ratio below a half means the usage
/// report is not about the request that was guessed (a cached prefix, a
/// different history, a partial count). Expressed as integers so the guard
/// needs no floating-point comparison.
pub const MIN_TOKEN_RATIO_DIVISOR: u128 = 2;
/// Upper end of the accepted ratio band, as a multiplier.
pub const MAX_TOKEN_RATIO_MULTIPLIER: u128 = 4;

/// Whether `provider / heuristic` lies inside the accepted band.
pub(super) const fn ratio_within_band(provider: u128, heuristic: u128) -> bool {
    heuristic > 0
        && provider.saturating_mul(MIN_TOKEN_RATIO_DIVISOR) >= heuristic
        && provider <= heuristic.saturating_mul(MAX_TOKEN_RATIO_MULTIPLIER)
}

/// Total sample weight after which the stored totals are halved.
///
/// A model's payload mix drifts; without decay the first sessions of a model's
/// life would outweigh every later observation. Halving keeps the ratio
/// responsive while still averaging out per-request noise.
pub const TOKEN_RATIO_DECAY_TOKENS: u64 = 4_000_000;

/// Built-in per-model context windows, matched by exact name or family prefix.
///
/// Entries are deliberately conservative: a window that is too small costs
/// some context, while one that is too large loses the conversation. Only
/// documented families are listed; everything else falls through to
/// [`UNKNOWN_CONTEXT_WINDOW`]. Order matters — more specific entries must come
/// before their prefixes (`gpt-4o` before `gpt-4`, `k3-256k` before `k3`).
///
/// A table cannot keep up with new models, which is why an unknown window is
/// reported as [`ContextWindowSource::Unknown`] rather than silently assumed:
/// callers can see the guess, override it, and never enforce a hard limit on
/// it. See [`ContextWindowResolver::resolve_detailed`].
pub const MODEL_CONTEXT_WINDOWS: &[(&str, usize)] = &[
    // Anthropic Claude, 1M families. These must precede the bare `claude`
    // entry below, which is the 200k floor for everything else in the family.
    ("claude-fable", CLAUDE_LONG_CONTEXT_WINDOW),
    ("claude-mythos", CLAUDE_LONG_CONTEXT_WINDOW),
    ("claude-opus-5", CLAUDE_LONG_CONTEXT_WINDOW),
    ("claude-sonnet-5", CLAUDE_LONG_CONTEXT_WINDOW),
    ("claude-haiku-5", CLAUDE_LONG_CONTEXT_WINDOW),
    ("claude-opus-4-8", CLAUDE_LONG_CONTEXT_WINDOW),
    ("claude-opus-4-7", CLAUDE_LONG_CONTEXT_WINDOW),
    ("claude-opus-4-6", CLAUDE_LONG_CONTEXT_WINDOW),
    ("claude-sonnet-4-6", CLAUDE_LONG_CONTEXT_WINDOW),
    // Anthropic Claude, everything else: 200k family floor.
    ("claude", CLAUDE_CONTEXT_WINDOW),
    // OpenAI.
    ("gpt-4o", 128_000),
    ("gpt-4.1", 1_000_000),
    ("gpt-4-turbo", 128_000),
    ("gpt-4", 8_192),
    ("gpt-3.5-turbo", 16_000),
    ("o1-mini", 128_000),
    ("o1", 200_000),
    ("o3", 200_000),
    ("o4-mini", 200_000),
    // Google Gemini.
    ("gemini-2.5-pro", 1_000_000),
    ("gemini-2.5-flash", 1_000_000),
    ("gemini-3", 1_000_000),
    // DeepSeek. The v4 family serves a much larger window than the legacy
    // chat/reasoner endpoints. Both spellings are listed because
    // [`family_matches`] only splits on `-`: `deepseek-v4.1-flash` matches the
    // dotted entry, a later `deepseek-v4-x` would match the hyphenated one.
    ("deepseek-v4.1", 1_000_000),
    ("deepseek-v4", 1_000_000),
    ("deepseek-chat", 64_000),
    ("deepseek-reasoner", 64_000),
    ("deepseek-r1", 64_000),
    // Meta Llama.
    ("llama-3.3", 128_000),
    ("llama-3.1", 128_000),
    // Alibaba Qwen.
    ("qwen3", 128_000),
    ("qwen2.5", 128_000),
    // Mistral.
    ("mistral-large", 128_000),
    // Moonshot Kimi. The hosted `kimi-for-coding` / `k3` family is 1M; the
    // `-256k` variant must come first because matching is prefix-based.
    ("k3-256k", 262_144),
    ("k3", 1_048_576),
    ("kimi", 262_144),
    // Zhipu GLM.
    ("glm-5", 200_000),
    ("glm-4.6", 200_000),
    ("glm-4", 128_000),
    // MiniMax.
    ("minimax-m2", 204_800),
    ("minimax", 204_800),
];

/// Per-model context-window overrides with an optional fallback.
///
/// The same shape is used by settings (`context_window`), client data
/// (`~/.codape/context_windows.json`), experiments, and the environment
/// parser:
///
/// ```json
/// {
///   "default": 128000,
///   "models": {
///     "my-gateway-alias": 200000
///   }
/// }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextWindowOverrides {
    /// Fallback window for models without a per-model entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<usize>,
    /// Per-model windows, keyed by model name.
    #[serde(default)]
    pub models: HashMap<String, usize>,
}

impl ContextWindowOverrides {
    /// Whether this source contributes no values.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.default.is_none() && self.models.is_empty()
    }

    /// Resolve a model within this source: a per-model value beats the
    /// source's default. Zero values are ignored.
    #[must_use]
    pub fn resolve(&self, model: &str) -> Option<usize> {
        lookup_model_window(&self.models, model).or_else(|| valid_window(self.default))
    }

    /// Drop blank model keys and zero windows in place.
    pub fn retain_valid(&mut self) {
        self.default = valid_window(self.default);
        self.models
            .retain(|model, tokens| !model.trim().is_empty() && *tokens > 0);
    }

    /// Parse overrides from the process environment.
    ///
    /// Reads [`CONTEXT_WINDOW_ENV`] as the global default and every
    /// `CODAPE_CONTEXT_WINDOW_<SANITIZED_MODEL>` as a per-model override.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_env_vars(std::env::vars())
    }

    /// Parse overrides from an arbitrary key/value iterator.
    ///
    /// This is the testable form of [`Self::from_env`]; invalid and zero
    /// values are ignored so the next source can supply a window.
    #[must_use]
    pub fn from_env_vars<I, K, V>(vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut overrides = Self::default();
        for (key, value) in vars {
            let key = key.as_ref();
            if key == CONTEXT_WINDOW_ENV {
                overrides.default = parse_window(value.as_ref());
                continue;
            }
            let Some(suffix) = key.strip_prefix(CONTEXT_WINDOW_MODEL_ENV_PREFIX) else {
                continue;
            };
            if suffix.is_empty() {
                continue;
            }
            if let Some(tokens) = parse_window(value.as_ref()) {
                overrides.models.insert(suffix.to_ascii_uppercase(), tokens);
            }
        }
        overrides
    }

    /// Parse the JSON file shape.
    ///
    /// # Errors
    ///
    /// Returns the serde error when the document is not a valid override map.
    pub fn from_json_str(json: &str) -> Result<Self, serde_json::Error> {
        let mut overrides: Self = serde_json::from_str(json)?;
        overrides.retain_valid();
        Ok(overrides)
    }

    /// Load overrides from a JSON file, returning `None` if the file is
    /// missing or invalid.
    #[must_use]
    pub fn from_json_file(path: &Path) -> Option<Self> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "could not read context window file {}: {error}",
                        path.display()
                    );
                }
                return None;
            }
        };
        match Self::from_json_str(&content) {
            Ok(overrides) => Some(overrides),
            Err(error) => {
                tracing::warn!("invalid context window file {}: {error}", path.display());
                None
            }
        }
    }

    /// Load the client-data override file for the active config home.
    #[must_use]
    pub fn load_client_data() -> Self {
        Self::from_json_file(&context_window_client_data_path()).unwrap_or_default()
    }

    /// Remember a window the provider stated, so the next session starts
    /// knowing it.
    ///
    /// The client-data file is the right home for this rather than
    /// `settings.json`: it is the source whose whole purpose is values learned
    /// about an endpoint, it is not a file a person maintains by hand, and it
    /// sits *below* settings and the environment in the resolution chain — so
    /// an explicit choice in either still wins, and nothing the user wrote is
    /// ever edited.
    ///
    /// The write is merge-in-place: other models already in the file keep
    /// their entries, and an existing entry that is already correct is left
    /// alone. A refused or failed write is a warning, never an error — the
    /// window is still known for the rest of this session.
    ///
    /// # Errors
    ///
    /// Returns the I/O or serialization error so a caller can report it. The
    /// engine does not: learning a window must not fail a turn.
    pub fn remember_provider_window(
        model: &str,
        tokens: usize,
        path: &Path,
    ) -> std::io::Result<()> {
        if model.trim().is_empty() || tokens == 0 {
            return Ok(());
        }
        let mut overrides = Self::from_json_file(path).unwrap_or_default();
        if overrides.models.get(model) == Some(&tokens) {
            return Ok(());
        }
        overrides.models.insert(model.to_string(), tokens);

        let json = serde_json::to_string_pretty(&overrides).map_err(std::io::Error::other)?;
        // Write beside the target and rename over it: a half-written file is
        // not valid JSON, and the next session would read it as absent and
        // lose every entry rather than just the new one.
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, json)?;
        std::fs::rename(&temporary, path)
    }
}

/// Where a resolved context window came from.
///
/// The window is used for two different jobs: choosing when to compact (a
/// guess that is too small merely compacts early) and refusing to send a
/// request at all (a guess that is too small fails a session that would have
/// worked). Those two must not be decided by the same anonymous number, so
/// the source travels with the window and a guessed one is never treated as
/// authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextWindowSource {
    /// `CODAPE_CONTEXT_WINDOW` or a per-model environment variable.
    Env,
    /// The settings file's `context_window` block.
    Settings,
    /// The client-data file (`~/.codape/context_windows.json`).
    ClientData,
    /// An experiment / feature-flag override.
    Experiment,
    /// The built-in [`MODEL_CONTEXT_WINDOWS`] table.
    Table,
    /// Nothing knew the model: [`UNKNOWN_CONTEXT_WINDOW`] is a guess.
    Unknown,
}

impl ContextWindowSource {
    /// Whether this window is a guess rather than a value someone supplied or
    /// documented.
    ///
    /// A guessed window may trigger compaction early; it must not be used to
    /// refuse a request, because being wrong about it turns a working session
    /// into a failed one.
    #[must_use]
    pub const fn is_guess(self) -> bool {
        matches!(self, Self::Unknown)
    }

    /// The short wire/log name for this source.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Settings => "settings",
            Self::ClientData => "client_data",
            Self::Experiment => "experiment",
            Self::Table => "table",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for ContextWindowSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A context window together with the source that decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedContextWindow {
    /// The window in tokens.
    pub tokens: usize,
    /// Which input decided it.
    pub source: ContextWindowSource,
}

impl ResolvedContextWindow {
    /// A window from a known source.
    #[must_use]
    pub const fn new(tokens: usize, source: ContextWindowSource) -> Self {
        Self { tokens, source }
    }
}

/// Resolve context windows from an ordered chain of sources.
///
/// Precedence (highest first):
/// 1. environment (per-model, then global)
/// 2. settings (per-model, then default)
/// 3. client data (per-model, then default)
/// 4. experiment/feature flag (per-model, then default)
/// 5. built-in model table
/// 6. [`UNKNOWN_CONTEXT_WINDOW`]
///
/// Source order is authoritative: a global default in a higher-priority source
/// beats a per-model entry in a lower-priority one, while within a single
/// source a per-model entry beats that source's default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextWindowResolver {
    /// Process-environment overrides.
    pub env: ContextWindowOverrides,
    /// Settings-file overrides.
    pub settings: ContextWindowOverrides,
    /// Client-data file overrides.
    pub client_data: ContextWindowOverrides,
    /// Experiment/feature-flag overrides.
    pub experiment: ContextWindowOverrides,
}

impl ContextWindowResolver {
    /// Build a resolver from all four override sources.
    #[must_use]
    pub const fn new(
        env: ContextWindowOverrides,
        settings: ContextWindowOverrides,
        client_data: ContextWindowOverrides,
        experiment: ContextWindowOverrides,
    ) -> Self {
        Self {
            env,
            settings,
            client_data,
            experiment,
        }
    }

    /// Build a resolver from the sources core can read on its own: the process
    /// environment and the client-data file.
    ///
    /// Settings and experiment overrides are layered in by the config crate
    /// with [`Self::with_settings`] and [`Self::with_experiment`].
    #[must_use]
    pub fn from_env_and_client_data() -> Self {
        Self {
            env: ContextWindowOverrides::from_env(),
            client_data: ContextWindowOverrides::load_client_data(),
            ..Self::default()
        }
    }

    /// Attach settings overrides.
    #[must_use]
    pub fn with_settings(mut self, settings: ContextWindowOverrides) -> Self {
        self.settings = settings;
        self
    }

    /// Attach experiment/feature-flag overrides.
    #[must_use]
    pub fn with_experiment(mut self, experiment: ContextWindowOverrides) -> Self {
        self.experiment = experiment;
        self
    }

    /// Resolve the window for a model name.
    #[must_use]
    pub fn resolve(&self, model: &str) -> usize {
        self.resolve_detailed(model).tokens
    }

    /// Resolve the window for a model name, keeping the source that decided it.
    ///
    /// Callers that only need a number use [`Self::resolve`]; callers that
    /// decide whether to refuse a request need to know whether the number is
    /// documented or guessed, and use this.
    #[must_use]
    pub fn resolve_detailed(&self, model: &str) -> ResolvedContextWindow {
        for (source, kind) in [
            (&self.env, ContextWindowSource::Env),
            (&self.settings, ContextWindowSource::Settings),
            (&self.client_data, ContextWindowSource::ClientData),
            (&self.experiment, ContextWindowSource::Experiment),
        ] {
            if let Some(window) = source.resolve(model) {
                return ResolvedContextWindow::new(window, kind);
            }
        }
        table_context_window(model).map_or(
            ResolvedContextWindow::new(UNKNOWN_CONTEXT_WINDOW, ContextWindowSource::Unknown),
            |window| ResolvedContextWindow::new(window, ContextWindowSource::Table),
        )
    }
}

/// The Codape config home: `CLAUDE_CONFIG_DIR` when set, else `$HOME/.codape`.
///
/// The same convention [`context_window_client_data_path`] and
/// [`token_ratio_client_data_path`] follow, and the one `codape_config`
/// exposes. It lives here as well because `codape-core` does not depend on
/// that crate and the prompt compiler needs the directory.
#[must_use]
pub fn config_home_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home).join(".codape");
    }
    PathBuf::from(".codape")
}

/// Path to the client-data context-window file.
///
/// Uses `CLAUDE_CONFIG_DIR` when set, otherwise `$HOME/.codape`, matching
/// [`crate`]'s config home convention. Falls back to `.codape` when no home
/// directory can be determined.
#[must_use]
pub fn context_window_client_data_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir).join(CONTEXT_WINDOW_CLIENT_DATA_FILE);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home)
            .join(".codape")
            .join(CONTEXT_WINDOW_CLIENT_DATA_FILE);
    }
    PathBuf::from(".codape").join(CONTEXT_WINDOW_CLIENT_DATA_FILE)
}

/// Path to the client-data token-ratio file.
///
/// Located beside [`context_window_client_data_path`] so both learned facts
/// live in the same directory and obey the same config-home convention.
#[must_use]
pub fn token_ratio_client_data_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir).join(TOKEN_RATIO_CLIENT_DATA_FILE);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home)
            .join(".codape")
            .join(TOKEN_RATIO_CLIENT_DATA_FILE);
    }
    PathBuf::from(".codape").join(TOKEN_RATIO_CLIENT_DATA_FILE)
}

/// How many provider tokens one heuristic token is worth, per model.
///
/// Compaction triggers and context windows are stated in the provider's
/// tokens, while the strategies count `chars / 4`; the two rulers disagree by
/// a factor that depends on the payload (JSON and code tokenize denser, prose
/// sparser). Once a response reports usage, that request is anchored on the
/// measurement itself. A fresh session has no measurement until its first
/// response, and its first compaction decision is exactly the one with no
/// measurement to lean on — so the ratios observed earlier are persisted per
/// model and used until a live measurement replaces them.
///
/// Samples are kept as sums rather than an average so repeated observations
/// weigh equally. Old samples decay (see [`TOKEN_RATIO_DECAY_TOKENS`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedTokenRatio {
    /// Provider-reported prompt tokens, summed over samples.
    #[serde(default)]
    pub provider_tokens: u64,
    /// Heuristically estimated tokens for the same requests, summed.
    #[serde(default)]
    pub heuristic_tokens: u64,
    /// Number of observations folded into the sums.
    #[serde(default)]
    pub samples: u32,
}

impl LearnedTokenRatio {
    /// Build a one-request sample, rejecting counts that cannot inform a
    /// useful ratio.
    ///
    /// The minimum sizes keep scaffolding-dominated requests out of the
    /// *persisted* average. A live measurement skips them (see
    /// [`Self::from_measurement`]): it describes a real request even when that
    /// request is small.
    #[must_use]
    pub const fn from_sample(provider_tokens: usize, heuristic_tokens: usize) -> Option<Self> {
        if provider_tokens < MIN_RATIO_SAMPLE_PROVIDER
            || heuristic_tokens < MIN_RATIO_SAMPLE_HEURISTIC
        {
            return None;
        }
        Self::from_measurement(provider_tokens, heuristic_tokens)
    }

    /// Build a translation sample from a live measurement.
    ///
    /// Only the band guard applies: the measurement describes the request
    /// that was just sent, whatever its size, so it may translate that
    /// request's budgets. A count whose ratio falls outside the band is not
    /// about this request (a cached prefix, a partial report) and teaches
    /// nothing.
    #[must_use]
    pub const fn from_measurement(provider_tokens: usize, heuristic_tokens: usize) -> Option<Self> {
        if provider_tokens == 0 || heuristic_tokens == 0 {
            return None;
        }
        if !ratio_within_band(provider_tokens as u128, heuristic_tokens as u128) {
            return None;
        }
        Some(Self {
            provider_tokens: provider_tokens as u64,
            heuristic_tokens: heuristic_tokens as u64,
            samples: 1,
        })
    }

    /// Whether the stored sums describe a ratio worth applying.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        self.heuristic_tokens > 0
            && ratio_within_band(self.provider_tokens.into(), self.heuristic_tokens.into())
    }

    /// The provider-to-heuristic ratio, or `1.0` when the sample is unusable.
    ///
    /// Token counts stay far below `2^52`, so `f64` represents them exactly;
    /// the ratio is for display and tests, never for arithmetic.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn ratio(&self) -> f64 {
        if self.provider_tokens == 0 {
            return 1.0;
        }
        self.provider_tokens as f64 / self.heuristic_tokens.max(1) as f64
    }

    /// Translate a budget stated in provider tokens into heuristic units.
    ///
    /// Scales in both directions: a denser provider tokenizer (ratio above
    /// one) shrinks the budget so a strategy trims enough, and a sparser one
    /// (ratio below one) grows it so a strategy does not trim more than the
    /// provider would ask for. An unusable sample leaves the budget alone.
    #[must_use]
    pub fn translate(&self, budget_tokens: usize) -> usize {
        if !self.is_usable() {
            return budget_tokens;
        }
        let translated = (budget_tokens as u128).saturating_mul(u128::from(self.heuristic_tokens))
            / u128::from(self.provider_tokens);
        usize::try_from(translated).unwrap_or(usize::MAX)
    }

    /// Fold another sample in, decaying the totals once they get large.
    pub fn merge(&mut self, sample: Self) {
        self.provider_tokens = self.provider_tokens.saturating_add(sample.provider_tokens);
        self.heuristic_tokens = self
            .heuristic_tokens
            .saturating_add(sample.heuristic_tokens);
        self.samples = self.samples.saturating_add(sample.samples);
        if self.provider_tokens.max(self.heuristic_tokens) > TOKEN_RATIO_DECAY_TOKENS {
            self.provider_tokens /= 2;
            self.heuristic_tokens /= 2;
            self.samples /= 2;
        }
    }
}

/// Learned token ratios for every model that has reported usage.
///
/// The same client-data home as the learned context windows: values learned
/// from an endpoint, never hand-maintained, and never consulted once a live
/// measurement is available.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenRatioStore {
    /// Per-model samples, keyed by model name.
    #[serde(default)]
    pub models: HashMap<String, LearnedTokenRatio>,
}

impl TokenRatioStore {
    /// Parse the JSON file shape, dropping entries that cannot be used.
    ///
    /// # Errors
    ///
    /// Returns the serde error when the document is not a valid store.
    pub fn from_json_str(json: &str) -> Result<Self, serde_json::Error> {
        let mut store: Self = serde_json::from_str(json)?;
        store
            .models
            .retain(|model, ratio| !model.trim().is_empty() && ratio.is_usable());
        Ok(store)
    }

    /// Load a store, returning `None` if the file is missing or invalid.
    #[must_use]
    pub fn from_json_file(path: &Path) -> Option<Self> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "could not read token ratio file {}: {error}",
                        path.display()
                    );
                }
                return None;
            }
        };
        match Self::from_json_str(&content) {
            Ok(store) => Some(store),
            Err(error) => {
                tracing::warn!("invalid token ratio file {}: {error}", path.display());
                None
            }
        }
    }

    /// Load the client-data store for the active config home.
    #[must_use]
    pub fn load_client_data() -> Self {
        Self::from_json_file(&token_ratio_client_data_path()).unwrap_or_default()
    }

    /// Look up a model, falling back to a normalized-name match so an alias
    /// recorded through one router answers for the same model behind another.
    #[must_use]
    pub fn resolve(&self, model: &str) -> Option<LearnedTokenRatio> {
        if let Some(ratio) = self.models.get(model) {
            return Some(*ratio);
        }
        let target = normalized_model_name(model);
        self.models
            .iter()
            .find(|(key, _)| normalized_model_name(key) == target)
            .map(|(_, ratio)| *ratio)
    }

    /// Merge one observation into the file for a model.
    ///
    /// Merge-in-place and atomic, exactly like
    /// [`ContextWindowOverrides::remember_provider_window`]: other models keep
    /// their entries and a half-written file can never replace a good one.
    /// Returns the model's updated totals so the caller can keep the same
    /// value in memory.
    ///
    /// # Errors
    ///
    /// Returns the I/O or serialization error; learning a ratio must not fail
    /// a turn, so the caller only warns.
    pub fn remember_token_ratio(
        model: &str,
        sample: LearnedTokenRatio,
        path: &Path,
    ) -> std::io::Result<LearnedTokenRatio> {
        let mut store = Self::from_json_file(path).unwrap_or_default();
        let key = if store.models.contains_key(model) {
            model.to_string()
        } else {
            let target = normalized_model_name(model);
            store
                .models
                .keys()
                .find(|key| normalized_model_name(key) == target)
                .cloned()
                .unwrap_or_else(|| model.to_string())
        };
        let entry = store.models.entry(key).or_default();
        entry.merge(sample);
        let updated = *entry;

        let json = serde_json::to_string_pretty(&store).map_err(std::io::Error::other)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, json)?;
        std::fs::rename(&temporary, path)?;
        Ok(updated)
    }
}

/// Normalize a model name for lookup and matching.
///
/// Lower-cases the name, drops a trailing `[1m]` marker, and strips common
/// provider/router prefixes (`models/`, `anthropic/`, `openai/`,
/// `bedrock/`, regional `us.`/`eu.` prefixes, and similar). The result is
/// what the table matcher and normalized map lookups compare against.
#[must_use]
pub fn normalized_model_name(name: &str) -> String {
    const PREFIXES: &[&str] = &[
        "models/",
        "anthropic/",
        "anthropic.",
        "openai/",
        "openai.",
        "google/",
        "google.",
        "vertex/",
        "bedrock/",
        "openrouter/",
        "azure/",
        "aws/",
        "meta/",
        "meta-llama/",
        "deepseek/",
        "mistral/",
        "qwen/",
        "x-ai/",
        "us.",
        "eu.",
        "apac.",
    ];

    let mut normalized = name.trim().to_ascii_lowercase();
    if let Some(stripped) = normalized.strip_suffix("[1m]") {
        normalized = stripped.trim_end().to_string();
    }
    loop {
        let before = normalized.clone();
        for prefix in PREFIXES {
            if let Some(rest) = normalized.strip_prefix(prefix) {
                normalized = rest.to_string();
            }
        }
        if normalized == before {
            break;
        }
    }
    // Then any remaining router namespace. The list above is a decade of
    // conventions (`openai/`, `bedrock/`, `vertex/`), but a gateway can put
    // *anything* in front of a model id — `z-ai/glm-5.3-flash`, `moonshot/k3`,
    // a self-hosted `team-proxy/llama-3.3` — and no hand-maintained list keeps
    // up. The namespace is not part of the model: it names who serves it, and
    // every table below is keyed by what the model *is*. Nothing in these tables
    // contains a `/`, so dropping a leading segment cannot invent a match that
    // was meant for a different id.
    while let Some((_, rest)) = normalized.split_once('/') {
        let rest = rest.trim();
        if rest.is_empty() {
            break;
        }
        normalized = rest.to_string();
    }
    normalized
}

/// Sanitize a model name for use in an environment variable suffix.
///
/// Upper-cases the name and replaces every non-alphanumeric character with
/// `_`. Distinct names can collide (for example `a.b` and `a-b`), so the
/// per-model environment form is best reserved for conventional model ids.
#[must_use]
pub fn sanitized_model_env_name(name: &str) -> String {
    name.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

pub(super) fn parse_window(value: &str) -> Option<usize> {
    value
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|tokens| *tokens > 0)
}

pub(super) fn valid_window(window: Option<usize>) -> Option<usize> {
    window.filter(|tokens| *tokens > 0)
}

pub(super) fn model_name_candidates(name: &str) -> Vec<String> {
    let trimmed = name.trim();
    let mut candidates = Vec::with_capacity(4);
    if trimmed.is_empty() {
        return candidates;
    }
    candidates.push(trimmed.to_string());
    let lower = trimmed.to_ascii_lowercase();
    if !candidates.contains(&lower) {
        candidates.push(lower);
    }
    let normalized = normalized_model_name(trimmed);
    if !candidates.contains(&normalized) {
        candidates.push(normalized);
    }
    candidates
}

pub(super) fn lookup_model_window(models: &HashMap<String, usize>, name: &str) -> Option<usize> {
    if models.is_empty() {
        return None;
    }

    // Exact and case-normalized candidates first, then the sanitized form used
    // by per-model environment variables (which stores upper-case keys).
    for candidate in model_name_candidates(name) {
        if let Some(window) = models.get(&candidate).and_then(|v| valid_window(Some(*v))) {
            return Some(window);
        }
        let sanitized = sanitized_model_env_name(&candidate);
        if let Some(window) = models.get(&sanitized).and_then(|v| valid_window(Some(*v))) {
            return Some(window);
        }
    }

    // Then compare fully normalized keys, so a map key written as
    // `anthropic/claude-sonnet-4-6` still matches `claude-sonnet-4-6`.
    let target = normalized_model_name(name);
    let mut matches: Vec<(&String, usize)> = models
        .iter()
        .filter(|(key, _)| normalized_model_name(key) == target)
        .filter_map(|(key, tokens)| valid_window(Some(*tokens)).map(|tokens| (key, tokens)))
        .collect();
    matches.sort_by(|left, right| left.0.cmp(right.0));
    matches.first().map(|(_, tokens)| *tokens)
}

/// Whether a normalized model name belongs to a model family.
///
/// Exact match or a dated/provider-suffixed variant, so `claude-sonnet-4-6`
/// does not match `claude-sonnet-4-60` and `claude-opus-4-6` does not match
/// `claude-opus-4-6x`. The separator check is what keeps prefix matching
/// honest.
#[must_use]
pub fn family_matches(normalized: &str, prefix: &str) -> bool {
    normalized == prefix
        || normalized
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('-'))
}

pub(super) fn table_context_window(name: &str) -> Option<usize> {
    let normalized = normalized_model_name(name);
    table_family_lookup(MODEL_CONTEXT_WINDOWS, &normalized)
}

/// Find `normalized` in a family-keyed table.
///
/// Two passes, and the order is the whole point. The strict pass
/// ([`family_matches`], where only `-` continues a family) runs first so an
/// existing entry keeps resolving exactly as it did: a table that lists both
/// `glm-4` and `glm-4.6` means those to be *different* models, and a relaxed
/// first pass would let `glm-4.6-xxx` answer to whichever is listed earlier.
/// The relaxed pass runs only when nothing matched at all, and then a `.` is
/// accepted as a family boundary too — which is what makes `glm-5.3-flash`
/// resolve through `glm-5` instead of falling off the table entirely.
///
/// Falling off the table is not a cosmetic miss. An unresolved name comes back as
/// [`UNKNOWN_CONTEXT_WINDOW`] with [`ContextWindowSource::Unknown`], and
/// `retry_ceiling` refuses to raise an output ceiling for a window it considers a
/// guess — so a reasoning model that fills its ceiling with thinking gets one
/// chance and then reports `error_no_output`. That is how
/// `biped-contact-dynamics`, `ks-solver-cpp` and `coq-block-bound` ended.
fn table_family_lookup<T>(table: &[(&str, T)], normalized: &str) -> Option<T>
where
    T: Copy,
{
    table
        .iter()
        .find(|(prefix, _)| family_matches(normalized, prefix))
        .or_else(|| {
            table
                .iter()
                .find(|(prefix, _)| family_matches_dotted(normalized, prefix))
        })
        .map(|(_, value)| *value)
}

/// [`family_matches`], additionally accepting `.` as the family boundary.
fn family_matches_dotted(normalized: &str, prefix: &str) -> bool {
    normalized == prefix
        || normalized
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(['-', '.']))
}

/// The largest `max_tokens` a model accepts in one request.
///
/// This is a different number from the context window and the two are easy to
/// conflate: a 1M-window model can still cap its *output* at 128k, and a
/// request whose `max_tokens` exceeds that cap is rejected outright rather than
/// trimmed. The ceiling matters because the extended-thinking budget is
/// expressed on the same request — `effort=max` asks for a 65 536-token
/// thinking budget, and a model whose output cap is below that would 400 on
/// every turn.
///
/// A table cannot keep up with new models, so an unknown model returns `None`
/// and the caller leaves the ceiling alone. Guessing low would silently cost
/// output; guessing high would fail the request. Saying nothing is the answer
/// that keeps the old behaviour for every model this build does not know.
pub const MODEL_MAX_OUTPUT_TOKENS: &[(&str, u32)] = &[
    // Anthropic Claude. The 1M-context families all document a 128k output cap.
    // Haiku 4.5 is the notable exception at 64k, and it is the model this table
    // exists for: `effort=max`'s 65 536 budget is already over its cap.
    ("claude-fable", 128_000),
    ("claude-mythos", 128_000),
    ("claude-opus-5", 128_000),
    ("claude-sonnet-5", 128_000),
    ("claude-haiku-5", 128_000),
    ("claude-opus-4-8", 128_000),
    ("claude-opus-4-7", 128_000),
    ("claude-opus-4-6", 128_000),
    ("claude-sonnet-4-6", 128_000),
    ("claude-haiku-4-5", 64_000),
    // Older Claude: 8192 output on the 3.x and 3.5 generations.
    ("claude-3-5", 8_192),
    ("claude-3", 4_096),
    // OpenAI.
    ("gpt-4o", 16_384),
    ("gpt-4.1", 32_768),
    ("o1", 100_000),
    ("o3", 100_000),
    ("o4-mini", 100_000),
    // DeepSeek: an 8k output cap behind a 64k window on the legacy endpoints.
    // The v4 family raises both; 32k matches the ceiling the gateway accepts
    // and is what [`crate::engine::QueryEngine::DEFAULT_MAX_TOKENS`] already
    // asks for, so listing it keeps `retry_ceiling` usable rather than made out
    // of a guess.
    ("deepseek-v4.1", 32_768),
    ("deepseek-v4", 32_768),
    ("deepseek-chat", 8_192),
    ("deepseek-reasoner", 8_192),
];

/// The `max_tokens` ceiling for a model, when this build knows it.
#[must_use]
pub fn table_max_output_tokens(name: &str) -> Option<u32> {
    let normalized = normalized_model_name(name);
    table_family_lookup(MODEL_MAX_OUTPUT_TOKENS, &normalized)
}
