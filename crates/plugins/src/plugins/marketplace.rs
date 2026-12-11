//! Where a plugin comes from: the marketplace listing types, the
//!
//! Split out of the plugins monolith.

use super::pins::is_full_commit_sha;
use super::*;

/// Marketplace plugin listing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketplacePlugin {
    /// Plugin name.
    pub name: String,
    /// Current version.
    pub version: String,
    /// Download URL for the plugin archive.
    pub url: String,
    /// Description.
    pub description: String,
}

/// Errors from marketplace operations.
#[derive(Debug, thiserror::Error)]
pub enum MarketplaceError {
    /// URL is not HTTPS.
    #[error("marketplace URL must use HTTPS: {0}")]
    InsecureUrl(String),
    /// URL is malformed.
    #[error("invalid marketplace URL: {0}")]
    InvalidUrl(String),
    /// URL is not in the allowlist.
    #[error("marketplace URL not in allowlist: {0}")]
    NotAllowed(String),
}

/// Marketplace connection state.
#[derive(Debug)]
pub struct MarketplaceConnection {
    /// The marketplace name.
    pub name: String,
    /// Base URL for the marketplace API.
    pub base_url: String,
    /// HTTP client for API calls.
    pub client: Client,
    /// Endpoint path for listing plugins (default: `/api/plugins`).
    pub list_endpoint: String,
    /// Endpoint path template for downloading a plugin (default: `/api/plugins/{name}/download`).
    pub download_endpoint: String,
}

/// Where a plugin is installed from.
///
/// Codape is local-first, so the source kinds that earn their place are the
/// ones that work without a package registry behind them: a directory on this
/// machine, a git repository, and a plain HTTPS archive. Marketplace listings
/// stay where they were, behind [`PluginManager::install_plugin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSource {
    /// A listing fetched from a registered marketplace over HTTPS.
    Marketplace {
        /// Listing name.
        name: String,
    },
    /// A directory on this machine holding a `plugin.json`.
    LocalDir(PathBuf),
    /// A git repository, cloned shallowly.
    Git {
        /// Clone URL.
        url: String,
        /// Branch, tag, or full commit SHA to check out.
        rev: Option<String>,
    },
    /// A subdirectory of a git repository, cloned and then narrowed to `path`.
    ///
    /// The reference's `git-subdir` source. The clone, transport validation and
    /// commit pinning are the git path's; the only addition is that the plugin
    /// directory is a named subdirectory rather than the repository root, and
    /// that name may not escape the clone.
    GitSubdir {
        /// Clone URL.
        url: String,
        /// Directory inside the repository that holds `plugin.json`.
        path: String,
        /// Branch or tag to check out (the reference's `ref`).
        rev: Option<String>,
        /// Full commit SHA to check out and pin to.
        sha: Option<String>,
    },
    /// A GitHub repository in `owner/repo` shorthand.
    ///
    /// The reference's `github` source. Resolved to
    /// `https://github.com/<owner>/<repo>.git` and installed by the git path, so
    /// the transport validation, `GIT_TERMINAL_PROMPT=0` and commit pinning all
    /// apply unchanged.
    Github {
        /// Repository in `owner/repo` form.
        repo: String,
        /// Branch or tag to check out (the reference's `ref`).
        rev: Option<String>,
        /// Full commit SHA to check out and pin to.
        sha: Option<String>,
    },
    /// A `plugin.tar.gz` (or `.tgz`) fetched over HTTPS.
    Archive {
        /// Archive URL.
        url: String,
        /// Expected SHA-256 of the archive, if the caller pinned one.
        sha256: Option<String>,
    },
    /// A source kind the reference defines but Codape does not implement.
    ///
    /// Recognised so the refusal is explicit rather than a fall-through to "a
    /// marketplace listing that could not be downloaded": `install_plugin`
    /// routes a listing whose url is not a marketplace URL straight here, so a
    /// third-party listing must not be able to name a source that executes.
    Unsupported {
        /// The recognised scheme (`npm`, `command`).
        kind: String,
    },
}

/// The `owner/repo` shorthand in a spec string becomes a git clone URL.
pub(super) fn github_clone_url(repo: &str) -> Result<String, String> {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("github source '{repo}' is not in owner/repo form"));
    };
    for segment in [owner, name] {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || !segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(format!("github source '{repo}' is not in owner/repo form"));
        }
    }
    Ok(format!("https://github.com/{owner}/{name}.git"))
}

/// Split an optional `@rev` suffix off a spec's payload.
///
/// The *last* `@` wins so that a scp-like clone URL (`git@host:path`), which has
/// its own `@`, keeps its owner.
fn split_rev(spec: &str) -> (&str, Option<&str>) {
    match spec.rsplit_once('@') {
        Some((head, rev)) if !rev.is_empty() => (head, Some(rev)),
        _ => (spec, None),
    }
}

/// A revision that reads as a full commit SHA is a `sha`; anything else is a
/// branch or tag (`ref`).
fn classify_rev(rev: Option<&str>) -> (Option<String>, Option<String>) {
    match rev {
        Some(r) if is_full_commit_sha(r) => (None, Some(r.to_string())),
        Some(r) => (Some(r.to_string()), None),
        None => (None, None),
    }
}

/// Which revision to check out: an explicit commit wins over a branch or tag.
///
/// A `sha` that is not a full commit SHA is refused here rather than passed to
/// `git` as if it were a branch name — a caller that asked for a commit and
/// silently got a branch tip is the failure this avoids.
pub(super) fn checkout_rev<'a>(
    rev: Option<&'a str>,
    sha: Option<&'a str>,
) -> Result<Option<&'a str>, String> {
    if let Some(sha) = sha
        && !is_full_commit_sha(sha)
    {
        return Err(format!(
            "'{sha}' is not a full 40-character commit SHA, so it cannot be a source's sha"
        ));
    }
    Ok(sha.or(rev))
}

/// Why an [`PluginSource::Unsupported`] kind is not implemented.
#[must_use]
pub fn unsupported_source_reason(kind: &str) -> String {
    match kind {
        // The reference's own message for this branch, quoted so the gap is
        // attributed rather than invented.
        "npm" => "NPM marketplace sources not yet implemented".to_string(),
        "command" => "a command source runs a command named by a marketplace entry; Codape \
                      has no sandbox for that and no consent step, so it is not implemented"
            .to_string(),
        other => format!("source kind '{other}' is not implemented"),
    }
}

impl PluginSource {
    /// Classify a source argument.
    ///
    /// An existing directory is a local source; something that looks like a git
    /// remote is cloned; an HTTPS URL ending in `.tar.gz`/`.tgz` is downloaded.
    /// Anything else is treated as a marketplace listing name, which is what
    /// `codape plugin install <name>` has always meant.
    ///
    /// The reference's structured sources that a string cannot express by shape
    /// alone get a `scheme:` prefix: `github:owner/repo[@rev]` and
    /// `git-subdir:<url>#<path>[@rev]`. The schemes Codape deliberately does not
    /// implement (`npm:`, `command:`) are recognised so they refuse out loud
    /// instead of being mistaken for a marketplace plugin by that name.
    #[must_use]
    pub fn detect(spec: &str) -> Self {
        if let Some(rest) = spec.strip_prefix("github:") {
            let (repo, rev) = split_rev(rest);
            let (rev, sha) = classify_rev(rev);
            return Self::Github {
                repo: repo.to_string(),
                rev,
                sha,
            };
        }
        if let Some(rest) = spec.strip_prefix("git-subdir:") {
            let (url, tail) = rest.split_once('#').unwrap_or((rest, ""));
            let (path, rev) = split_rev(tail);
            let (rev, sha) = classify_rev(rev);
            return Self::GitSubdir {
                url: url.to_string(),
                path: path.to_string(),
                rev,
                sha,
            };
        }
        for scheme in ["npm", "command"] {
            if spec
                .strip_prefix(scheme)
                .is_some_and(|rest| rest.starts_with(':'))
            {
                return Self::Unsupported {
                    kind: scheme.to_string(),
                };
            }
        }
        if std::path::Path::new(spec).is_dir() {
            return Self::LocalDir(PathBuf::from(spec));
        }
        if looks_like_git_url(spec) {
            return Self::Git {
                url: spec.to_string(),
                rev: None,
            };
        }
        if spec.starts_with("https://")
            && (ends_with_ignore_case(spec, ".tar.gz") || ends_with_ignore_case(spec, ".tgz"))
        {
            return Self::Archive {
                url: spec.to_string(),
                sha256: None,
            };
        }
        Self::Marketplace {
            name: spec.to_string(),
        }
    }

    /// Whether this source needs a marketplace connection.
    #[must_use]
    pub const fn is_marketplace(&self) -> bool {
        matches!(self, Self::Marketplace { .. })
    }
}

/// Whether a string looks like a git remote rather than a plugin name.
fn looks_like_git_url(spec: &str) -> bool {
    const GIT_SCHEMES: [&str; 5] = ["https://", "ssh://", "git://", "git+https://", "file://"];
    if GIT_SCHEMES.iter().any(|s| spec.starts_with(s)) {
        let lowered = spec.to_ascii_lowercase();
        // Only the well-known forges are guessed at without a `.git` suffix;
        // anything else needs the suffix to be recognised.
        return ends_with_ignore_case(spec, ".git")
            || lowered.contains("github.com/")
            || lowered.contains("gitlab.com/")
            || lowered.contains("codeberg.org/")
            || lowered.contains("bitbucket.org/");
    }
    is_scp_like_git_url(spec)
}

/// Whether `text` ends with `suffix`, ignoring ASCII case.
fn ends_with_ignore_case(text: &str, suffix: &str) -> bool {
    text.get(text.len().saturating_sub(suffix.len())..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

/// Whether a string uses git's `user@host:path` shorthand.
fn is_scp_like_git_url(spec: &str) -> bool {
    let Some((user_host, path)) = spec.split_once(':') else {
        return false;
    };
    !path.is_empty()
        && !user_host.is_empty()
        && user_host.contains('@')
        && !user_host.contains('/')
        && !user_host.contains(' ')
}

/// Refuse git transports that run commands.
///
/// `git clone ext::sh -c '...'` runs an arbitrary command, so the transport is
/// checked before `git` is ever spawned. Only transports that fetch from a
/// remote (or from a local path) are allowed.
pub(super) fn validate_git_url(url: &str) -> Result<(), String> {
    // `ext::` (and friends) hand the "URL" to a shell. The transport prefix is
    // whatever precedes the first `::`, so a plain `https://` URL is unaffected.
    if let Some((transport, _)) = url.split_once("::") {
        let named_transport = !transport.is_empty()
            && transport
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-');
        if named_transport {
            return Err(format!(
                "refusing git URL '{url}': the {transport}:: transport can run arbitrary \
                 commands"
            ));
        }
    }
    let allowed = url.starts_with("https://")
        || url.starts_with("ssh://")
        || url.starts_with("git://")
        || url.starts_with("git+https://")
        || url.starts_with("file://")
        || is_scp_like_git_url(url);
    if !allowed {
        return Err(format!(
            "refusing git URL '{url}': expected https://, ssh://, git://, file:// or \
             user@host:path"
        ));
    }
    Ok(())
}
