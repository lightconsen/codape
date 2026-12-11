//! Which environment variables are credentials, and which names a scrubber
//! must blank before an environment reaches a child process.

/// Environment variables whose exact names carry this session's provider
/// credentials, and are therefore never handed to a child process.
const CREDENTIAL_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_OAUTH_TOKEN",
    "CODAPE_API_KEY",
    "CODAPE_AUTH_TOKEN",
    "CODAPE_CUSTOM_HEADERS",
    "OPENAI_API_KEY",
    "GROQ_API_KEY",
];

/// Name prefixes whose variables are this session's identity and telemetry
/// configuration rather than the child's own business.
///
/// `CLAUDE_` covers `CLAUDE_CODE_OAUTH_TOKEN` and the `CLAUDE_CODE_*` switches;
/// `OTEL_` covers exporter endpoints and the `Authorization` headers some of
/// them carry; `AWS_` covers the Bedrock credential chain the session
/// configures for its own provider.
const CREDENTIAL_PREFIXES: &[&str] = &["CLAUDE_", "OTEL_", "AWS_"];

/// Whether a single variable name is one this process keeps to itself.
///
/// The rule is "strip when the child does not need it": a tool or MCP server
/// spawned by this session is not itself a provider client, so it is given the
/// variables it names and not the session's credentials. A child that *is* a
/// provider client — one launched with an explicitly configured environment —
/// gets back whatever its own configuration names, because an explicit
/// environment entry always beats a removal.
///
/// [`crate::provider_config`]'s list is the source of truth: every key it
/// reads as a credential must pass this check, and the consistency test
/// pins it. The list used to be a hand-copied pair of tables that missed
/// `CODAPE_API_KEY` — the session's *primary* key landed in every child
/// process's `environ`.
#[must_use]
pub fn is_credential_key(key: &str) -> bool {
    CREDENTIAL_KEYS.contains(&key) || CREDENTIAL_PREFIXES.iter().any(|p| key.starts_with(p))
}

/// Pick out the credential-bearing names from a set of environment keys.
///
/// Split from [`credential_scrub_keys`] so the classification can be tested
/// against a fixed input instead of whatever the test process happens to be
/// running with.
#[must_use]
pub fn credential_scrub_keys_from<I, K>(keys: I) -> Vec<String>
where
    I: IntoIterator<Item = K>,
    K: AsRef<str>,
{
    keys.into_iter()
        .map(|k| k.as_ref().to_string())
        .filter(|k| is_credential_key(k))
        .collect()
}

/// The credential-bearing variables present in *this* process's environment.
///
/// Callers remove each of these from the child's inherited environment. Names
/// the child's own configuration sets are exempted by the caller, which re-adds
/// them afterwards.
#[must_use]
pub fn credential_scrub_keys() -> Vec<String> {
    credential_scrub_keys_from(std::env::vars().map(|(key, _)| key))
}
