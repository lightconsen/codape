//! Rule specs and their compilation: parsing `Tool(arg:pattern)` strings,
//! the matcher kinds, and turning a spec into matchers that follow the
//! compile context's path and shell conventions.

use std::path::Path;

use globset::{Glob, GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A parsed Claude-style permission rule.
///
/// Settings store the raw strings (`allow: ["Bash(git diff:*)"]`); this is the
/// parsed form. It is kept separate from [`PermissionRule`](crate::permissions::PermissionRule) so the legacy
/// programmatic rule API — and every struct literal that uses it — keeps
/// working unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRuleSpec {
    /// Tool the rule applies to.
    pub tool_name: String,
    /// Whether the rule allows, asks, or denies.
    pub action: PermissionAction,
    /// What the rule matches.
    pub matcher: RuleMatcher,
    /// The raw rule text, used in user-facing reasons.
    pub description: String,
}

/// What a parsed rule matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleMatcher {
    /// `Tool` — every call to the tool.
    WholeTool,
    /// `Tool(glob)` — path globs, matched against rule subjects.
    ///
    /// `*` does not cross a `/`; `**` does (`src/**` matches the whole tree).
    Glob {
        /// User-supplied patterns, kept for sub-agent recompilation.
        patterns: Vec<String>,
    },
    /// `Bash(prefix:*)` — the command starts with `prefix` at a word boundary.
    BashPrefix {
        /// Command prefix.
        prefix: String,
    },
    /// `Bash(glob)` — a glob over the whole command (`Bash(*)`, `Bash(ls *.rs)`).
    BashGlob {
        /// Command glob.
        pattern: String,
    },
}

/// One thing a permission rule is judged against for a call.
///
/// A call has one subject per command segment or file. Each subject carries the
/// candidate spellings of that same thing (the argument as typed, its absolute
/// form, its canonical form). Deny/ask rules match when **any** subject
/// matches; an allow rule must cover **every** subject, so a compound command
/// or a multi-file write is never auto-approved by a rule that only covers one
/// of its parts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuleSubject {
    /// Candidate spellings of this subject.
    pub forms: Vec<String>,
    /// Why this call cannot be fully modelled, if it cannot.
    ///
    /// An opaque call is never auto-approved by an allow rule; it asks (or is
    /// denied when no prompt is available). Deny and ask rules still match the
    /// segments that were recovered.
    pub opaque: Option<String>,
}

impl From<&str> for RuleSubject {
    fn from(value: &str) -> Self {
        Self::single(value)
    }
}

impl From<String> for RuleSubject {
    fn from(value: String) -> Self {
        Self::single(value)
    }
}

impl RuleSubject {
    /// Build a subject from its candidate spellings.
    #[must_use]
    pub fn new(forms: impl IntoIterator<Item = String>) -> Self {
        Self {
            forms: forms.into_iter().collect(),
            opaque: None,
        }
    }

    /// A subject with exactly one spelling.
    #[must_use]
    pub fn single(value: impl Into<String>) -> Self {
        Self {
            forms: vec![value.into()],
            opaque: None,
        }
    }

    /// Mark the call as not fully analysable, with the reason.
    #[must_use]
    pub fn with_opaque(mut self, reason: impl Into<String>) -> Self {
        self.opaque = Some(reason.into());
        self
    }
}

/// Errors from parsing a Claude-style permission rule.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PermissionRuleParseError {
    /// The rule is empty.
    #[error("permission rule is empty")]
    Empty,
    /// The tool name is empty.
    #[error("permission rule tool name is empty")]
    MissingToolName,
    /// The rule has an unmatched parenthesis.
    #[error("permission rule {0:?} has an unbalanced '('")]
    UnbalancedParentheses(String),
    /// The specifier is empty.
    #[error("permission rule {0:?} has an empty specifier")]
    EmptySpecifier(String),
    /// A Bash prefix is empty.
    #[error("permission rule {0:?} has an empty command prefix")]
    EmptyBashPrefix(String),
    /// A glob did not compile.
    #[error("permission rule {0:?} has an invalid glob: {1}")]
    InvalidGlob(String, String),
}

/// Current directory and home used when compiling path rules.
#[derive(Debug, Clone, Copy)]
pub struct RuleCompileContext<'a> {
    /// Session working directory for relative paths.
    pub cwd: &'a Path,
    /// Home directory for `~` patterns, when known.
    pub home: Option<&'a Path>,
}

impl PermissionRuleSpec {
    /// Parse one Claude-style rule string.
    ///
    /// Accepted forms:
    /// - `Tool`
    /// - `Tool(glob)` for path tools, e.g. `Read(./.env)`, `Edit(src/**)`
    /// - `Bash(prefix:*)` for a command prefix
    /// - `Bash(glob)` for a command glob, e.g. `Bash(*)`, `Bash(ls *.rs)`
    pub fn parse(raw: &str, action: PermissionAction) -> Result<Self, PermissionRuleParseError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(PermissionRuleParseError::Empty);
        }

        let (tool_name, specifier) = match raw.find('(') {
            None => (raw, None),
            Some(open) => {
                if !raw.ends_with(')') {
                    return Err(PermissionRuleParseError::UnbalancedParentheses(
                        raw.to_string(),
                    ));
                }
                let close = raw.len() - 1;
                (
                    raw[..open].trim(),
                    Some(raw[open + 1..close].trim().to_string()),
                )
            }
        };

        if tool_name.is_empty() {
            return Err(PermissionRuleParseError::MissingToolName);
        }
        if tool_name.chars().any(char::is_whitespace) || tool_name.contains(')') {
            return Err(PermissionRuleParseError::UnbalancedParentheses(
                raw.to_string(),
            ));
        }

        let matcher = match specifier {
            None => RuleMatcher::WholeTool,
            Some(specifier) if specifier.is_empty() => {
                return Err(PermissionRuleParseError::EmptySpecifier(raw.to_string()));
            }
            Some(specifier) if is_shell_tool(tool_name) => parse_shell_matcher(&specifier, raw)?,
            Some(specifier) => {
                validate_path_glob(&specifier, raw)?;
                RuleMatcher::Glob {
                    patterns: vec![specifier],
                }
            }
        };

        Ok(Self {
            tool_name: tool_name.to_string(),
            action,
            matcher,
            description: raw.to_string(),
        })
    }
}

/// A tool whose specifier is a command, not a path.
pub(super) fn is_shell_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "bash" | "powershell" | "pwsh" | "sh" | "zsh" | "shell"
    )
}

pub(super) fn parse_shell_matcher(
    specifier: &str,
    raw: &str,
) -> Result<RuleMatcher, PermissionRuleParseError> {
    if let Some(prefix) = specifier.strip_suffix(":*") {
        let prefix = prefix.trim_end();
        if prefix.is_empty() {
            return Err(PermissionRuleParseError::EmptyBashPrefix(raw.to_string()));
        }
        return Ok(RuleMatcher::BashPrefix {
            prefix: prefix.to_string(),
        });
    }
    Glob::new(specifier)
        .map_err(|e| PermissionRuleParseError::InvalidGlob(raw.to_string(), e.to_string()))?;
    Ok(RuleMatcher::BashGlob {
        pattern: specifier.to_string(),
    })
}

pub(super) fn validate_path_glob(pattern: &str, raw: &str) -> Result<(), PermissionRuleParseError> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|_| ())
        .map_err(|e| PermissionRuleParseError::InvalidGlob(raw.to_string(), e.to_string()))
}

/// Per-tool exemptions from whole-tool allow rules.
///
/// A whole-tool allow rule names a tool and gives no path patterns: it says
/// "this tool, anywhere, is fine". For most tools that is the point. For a
/// *runner* — a tool that executes other work on the model's behalf — it is a
/// way to approve once and get anything, so the tool itself refuses the
/// shortcut.
///
/// These narrow **allow** rules only. A deny rule is evaluated before any
/// allow rule and is unaffected: a tool carrying either flag is still denied
/// by a deny rule.
///
/// Both flags are a property of the *call*, not only of the tool: the artifact
/// tool refuses the shortcut for its mutating actions and honours it for its
/// reads. Whoever resolves them therefore answers per input — a tool answers
/// `rule_exemptions_for(input)` in `codape-tools`, and a session hands the
/// engine a resolver that consults the registry (see
/// [`PermissionEngine::set_rule_exemptions_resolver`](crate::permission_engine::PermissionEngine::set_rule_exemptions_resolver)).
/// How a tool wants the permission checker to treat it by default.
///
/// Declared by the tool itself (the type lives here; the tools crate sets it
/// on `ToolCapabilities`) and consulted by the checker *instead of* its
/// hardcoded name tables. The audit's structural finding: three name tables
/// (`dangerous_tools`, `is_tool_read_only`, `is_edit_tool`) decided whether
/// a new tool was asked about, usable in plan mode, or auto-accepted by
/// AcceptEdits — a tool that forgot to be listed was silently auto-allowed
/// (LSP spawned arbitrary processes for months that way). A tool that
/// declares nothing falls back to the tables for compatibility with hosts
/// that never install declarations; every builtin tool declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToolPermissionClass {
    /// The checker asks before this tool runs by default.
    pub dangerous: bool,
    /// The checker auto-allows this tool in plan mode.
    pub read_only: bool,
    /// AcceptEdits auto-accepts this tool.
    pub edits_paths: bool,
}

/// Exemptions from whole-tool allow rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRuleExemptions {
    /// A whole-tool allow rule does not approve this tool — the rule is not
    /// honoured and the decision continues down the ordinary path.
    ///
    /// Only that: it neutralises a rule that matched. A tool carrying it that
    /// no rule matched still gets the ordinary mode default, so the flag is not
    /// "always prompt" (a mode that bypasses checks still allows) and being a
    /// no-op when there is nothing to refuse is intended.
    #[serde(default)]
    pub ignores_whole_tool_allow_rule: bool,
    /// The "always allow" choice is not offered for this tool, so an approval
    /// cannot be turned into a session-wide one.
    #[serde(default)]
    pub suppresses_always_allow_rule: bool,
}

impl ToolRuleExemptions {
    /// No exemptions — the state of every tool that declares none.
    pub const NONE: Self = Self {
        ignores_whole_tool_allow_rule: false,
        suppresses_always_allow_rule: false,
    };

    /// Whether this tool carries no exemptions at all.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.ignores_whole_tool_allow_rule && !self.suppresses_always_allow_rule
    }
}

/// Action a rule takes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum PermissionAction {
    /// Allow the operation.
    Allow,
    /// Ask for confirmation.
    Ask,
    /// Deny the operation.
    Deny,
}

/// Errors from the permission checker.
#[derive(Debug, Error)]
pub enum PermissionError {
    /// Invalid glob pattern in a rule.
    #[error("invalid glob pattern: {pattern}")]
    InvalidGlob {
        /// The pattern that failed to compile.
        pattern: String,
        /// The underlying error.
        source: globset::Error,
    },
}

/// Pre-compiled matcher for a rule.
pub(super) enum CompiledMatcher {
    /// Every call to the tool.
    WholeTool,
    /// Path globs; at least one must match a subject.
    Path(Vec<GlobMatcher>),
    /// Bash command prefix at a word boundary.
    BashPrefix { prefix: String },
    /// Bash command glob.
    BashGlob(GlobMatcher),
}

/// One rule ready for evaluation.
pub(super) struct CompiledRule {
    pub(super) tool_name: String,
    pub(super) action: PermissionAction,
    pub(super) matcher: CompiledMatcher,
    pub(super) description: String,
    /// Parsed form, kept so sub-agents can recompile against their own cwd.
    pub(super) spec: PermissionRuleSpec,
}

/// Compile one parsed rule into its matcher.
pub(super) fn compile_spec(
    spec: &PermissionRuleSpec,
    ctx: &RuleCompileContext<'_>,
) -> Result<CompiledRule, PermissionError> {
    let matcher = match &spec.matcher {
        RuleMatcher::WholeTool => CompiledMatcher::WholeTool,
        RuleMatcher::BashPrefix { prefix } => CompiledMatcher::BashPrefix {
            prefix: prefix.clone(),
        },
        RuleMatcher::BashGlob { pattern } => {
            let glob = Glob::new(pattern).map_err(|e| PermissionError::InvalidGlob {
                pattern: pattern.clone(),
                source: e,
            })?;
            CompiledMatcher::BashGlob(glob.compile_matcher())
        }
        RuleMatcher::Glob { patterns } => {
            let mut matchers = Vec::new();
            for pattern in patterns {
                for variant in path_pattern_variants(pattern, ctx) {
                    let glob = GlobBuilder::new(&variant)
                        .literal_separator(true)
                        .build()
                        .map_err(|e| PermissionError::InvalidGlob {
                            pattern: pattern.clone(),
                            source: e,
                        })?;
                    matchers.push(glob.compile_matcher());
                }
            }
            CompiledMatcher::Path(matchers)
        }
    };

    Ok(CompiledRule {
        tool_name: spec.tool_name.clone(),
        action: spec.action,
        matcher,
        description: spec.description.clone(),
        spec: spec.clone(),
    })
}

/// Normalize separators so the same rule works on every platform.
pub(super) fn normalize_separators(value: &str) -> String {
    value.replace('\\', "/")
}

/// The pattern forms a path rule is matched against.
///
/// Both the user spelling and an absolute form are compiled: the subject list
/// contains the raw argument and a cwd/home-resolved absolute path, and either
/// may be the one the user meant.
#[allow(clippy::option_if_let_else)]
pub(super) fn path_pattern_variants(pattern: &str, ctx: &RuleCompileContext<'_>) -> Vec<String> {
    let pattern = normalize_separators(pattern.trim());
    let mut variants = vec![pattern.clone()];

    let relative = pattern.strip_prefix("./").unwrap_or(&pattern);
    if relative != pattern && !relative.is_empty() {
        variants.push(relative.to_string());
    }

    let absolute = if let Some(rest) = pattern.strip_prefix("//") {
        Some(format!("/{rest}"))
    } else if pattern == "~" {
        ctx.home
            .map(|home| globset::escape(&normalize_separators(&home.to_string_lossy())))
    } else if let Some(rest) = pattern.strip_prefix("~/") {
        ctx.home.map(|home| {
            format!(
                "{}/{}",
                globset::escape(&normalize_separators(&home.to_string_lossy()))
                    .trim_end_matches('/'),
                rest
            )
        })
    } else if pattern.starts_with('/') {
        Some(pattern.clone())
    } else {
        let cwd = normalize_separators(&ctx.cwd.to_string_lossy());
        if cwd.is_empty() {
            None
        } else {
            Some(format!(
                "{}/{}",
                globset::escape(cwd.trim_end_matches('/')),
                relative
            ))
        }
    };

    if let Some(absolute) = absolute {
        if let Some(canonical) = canonical_pattern_variant(&absolute)
            && !variants.contains(&canonical)
        {
            variants.push(canonical);
        }
        if !variants.contains(&absolute) {
            variants.push(absolute);
        }
    }
    variants
}

/// Resolve the longest existing, glob-free prefix of a pattern.
///
/// A rule such as `Read(./link/**)` must match a file reached through a
/// symlink by its real location. The literal directory before the first glob
/// is canonicalized; the glob suffix is appended unchanged. A path that is a
/// symlink but whose target changes between the check and the tool call is a
/// residual TOCTOU risk no userspace matcher can remove.
pub(super) fn canonical_pattern_variant(pattern: &str) -> Option<String> {
    let glob_at = pattern.find(['*', '?', '[', '{']);
    if glob_at.is_none() {
        let path = std::path::Path::new(pattern);
        let canonical = canonicalize_lenient(path)?;
        return Some(globset::escape(&normalize_separators(
            &canonical.to_string_lossy(),
        )));
    }

    let glob_at = glob_at.unwrap_or(pattern.len());
    let literal = &pattern[..glob_at];
    let rest = &pattern[glob_at..];
    let directory_end = literal.rfind('/').map_or(0, |index| index + 1);
    if directory_end == 0 {
        return None;
    }
    let directory = &literal[..directory_end];
    let partial = &literal[directory_end..];
    let canonical = canonicalize_lenient(std::path::Path::new(directory))?;
    let mut out = globset::escape(&normalize_separators(&canonical.to_string_lossy()));
    if !out.ends_with('/') {
        out.push('/');
    }
    out.push_str(partial);
    out.push_str(rest);
    Some(out)
}

/// Resolve symlinks when possible; keep the path otherwise.
pub(super) fn canonicalize_lenient(path: &Path) -> Option<std::path::PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(strip_verbatim_prefix(canonical));
    }

    // A not-yet-created target: find the nearest existing ancestor, then
    // re-attach the missing components.
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path;
    loop {
        let name = current.file_name()?;
        suffix.push(name.to_os_string());
        let parent = current.parent()?;
        if parent.as_os_str().is_empty() {
            return None;
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for component in suffix.iter().rev() {
                base.push(component);
            }
            return Some(strip_verbatim_prefix(base));
        }
        current = parent;
    }
}

/// Windows canonical paths carry a `\\?\` prefix; rules do not.
pub(super) fn strip_verbatim_prefix(path: std::path::PathBuf) -> std::path::PathBuf {
    let text = path.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return std::path::PathBuf::from(format!(r"\\{rest}"));
    }
    text.strip_prefix(r"\\?\")
        .map_or(path, std::path::PathBuf::from)
}

/// Whether a command is the configured prefix at a word boundary.
///
/// Leading `NAME=value` environment assignments are skipped for matching, so a
/// `Bash(rm:*)` rule still covers `FOO=1 rm -rf /`. The rule text itself may
/// still include assignments if the caller wants them.
pub(super) fn bash_prefix_matches(command: &str, prefix: &str) -> bool {
    let command = command.trim_start();
    let stripped = crate::shell_security::strip_leading_env_assignments(command);
    [command, stripped]
        .into_iter()
        .any(|candidate| command_starts_with_prefix(candidate, prefix))
}

/// Whether a shell glob matches a command; deny/ask also try the env-stripped
/// spelling (see [`PermissionChecker::rule_matches_segment`]).
pub(super) fn bash_glob_matches(
    matcher: &GlobMatcher,
    form: &str,
    action: PermissionAction,
) -> bool {
    let form = form.trim_start();
    if matcher.is_match(form) {
        return true;
    }
    action != PermissionAction::Allow
        && matcher.is_match(crate::shell_security::strip_leading_env_assignments(form))
}

pub(super) fn command_starts_with_prefix(command: &str, prefix: &str) -> bool {
    command.strip_prefix(prefix).is_some_and(|rest| {
        rest.is_empty()
            || rest.starts_with(|c: char| {
                c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')')
            })
    })
}
