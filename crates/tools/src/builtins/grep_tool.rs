//! Grep tool — regex content search across files.

use regex::Regex;

use crate::context::{ToolError, ToolOutput};
use crate::tool::{Tool, ToolCapabilities, ToolContext, ToolDescriptor, ToolInput, ToolTier};
use async_trait::async_trait;
use std::path::PathBuf;

/// Maximum number of results to return.
const MAX_RESULTS: usize = 100;

/// Search file contents using regex patterns.
#[derive(Debug)]
pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn description(&self) -> Option<&'static str> {
        Some(
            "Searches file contents with a regular expression and returns the matches, the \
             matching file names, or counts. Narrow the search with `path` and `glob`; `-A`, \
             `-B`, `-C`, and `head_limit` control how much context and volume come back.",
        )
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "Grep".into(),
            tier: ToolTier::Baseline,
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["pattern"],
                "properties": {
                    "pattern": { "type": "string", "description": "Regex pattern to search for" },
                    "path": { "type": "string", "description": "Root directory to search (default: cwd)" },
                    "output_mode": { "type": "string", "enum": ["content", "files_with_matches", "count"], "description": "Output format (default: content)" },
                    "glob": { "type": "string", "description": "Only search files matching this glob" },
                    "-C": { "type": "number", "description": "Context lines before and after" },
                    "-A": { "type": "number", "description": "Context lines after match" },
                    "-B": { "type": "number", "description": "Context lines before match" },
                    "head_limit": { "type": "number", "description": "Maximum number of results" }
                }
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "matches": { "type": "string" }
                }
            }),
            requires_approval: false,
            is_enabled: true,
            is_read_only: true,
            is_concurrency_safe: true,
            interrupt_behavior: crate::tool::InterruptBehavior::RunToCompletion,
        }
    }

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            permission_class: Some(codape_core::permissions::ToolPermissionClass {
                dangerous: false,
                read_only: true,
                edits_paths: false,
            }),
            ..ToolCapabilities::default()
        }
    }

    async fn execute(
        &self,
        input: ToolInput,
        ctx: ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        use std::fmt::Write as _;

        let pattern = extract_string(&input.arguments, "pattern")?;
        let path = input
            .arguments
            .get("path")
            .and_then(|v| v.as_str())
            .map(String::from);
        let output_mode =
            extract_string_opt(&input.arguments, "output_mode").unwrap_or_else(|| "content".into());
        let glob_pattern = extract_string_opt(&input.arguments, "glob");
        let context = extract_number(&input.arguments, "-C").unwrap_or(0);
        let context = usize::try_from(context).unwrap_or(0);
        let context_i64 = i64::try_from(context).unwrap_or(i64::MAX);
        let after = extract_number(&input.arguments, "-A").unwrap_or(context_i64);
        let after = usize::try_from(after).unwrap_or(0);
        let before = extract_number(&input.arguments, "-B").unwrap_or(context_i64);
        let before = usize::try_from(before).unwrap_or(0);
        let head_limit = extract_number(&input.arguments, "head_limit")
            .unwrap_or_else(|| i64::try_from(MAX_RESULTS).unwrap_or(i64::MAX));
        let head_limit = usize::try_from(head_limit).unwrap_or(0);

        let regex = Regex::new(&pattern).map_err(|e| ToolError::InvalidInput {
            message: format!("invalid regex pattern: {e}"),
        })?;

        let root = path.as_ref().map_or_else(
            || ctx.cwd.to_path_buf(),
            |p| {
                let p = PathBuf::from(p);
                // A relative `path` is judged against the session's working
                // directory; the process cwd is an accident of how the
                // binary was launched. (`PathBuf::from("relative")` used to
                // hit the process cwd and searched the wrong tree.)
                if p.is_absolute() { p } else { ctx.cwd.join(p) }
            },
        );

        let glob_matcher = glob_pattern
            .as_ref()
            .map(|p| {
                globset::Glob::new(p)
                    .map(|g| g.compile_matcher())
                    .map_err(|e| ToolError::InvalidInput {
                        message: format!("invalid glob: {e}"),
                    })
            })
            .transpose()?;

        let mut results = Vec::new();
        let verified_root = crate::verified_fs::open_dir(&root, &ctx)?;
        let entries = verified_root
            .walk(100_000)
            .map_err(|error| ToolError::InvalidInput {
                message: format!("directory walk error: {error}"),
            })?;

        for entry in entries {
            if entry.kind != crate::verified_fs::EntryKind::File {
                continue;
            }
            let logical = root.join(&entry.relative);

            // Apply glob filter if specified
            if let Some(ref gm) = glob_matcher
                && !gm.is_match(&logical)
            {
                continue;
            }

            // Skip binary files.
            let Ok(mut file) = verified_root.open(&entry.relative) else {
                continue;
            };
            let mut content = String::new();
            if std::io::Read::read_to_string(&mut file, &mut content).is_err() {
                continue;
            }

            let lines: Vec<&str> = content.lines().collect();
            let mut file_matched = false;

            for (i, line) in lines.iter().enumerate() {
                if regex.is_match(line) {
                    file_matched = true;
                    if matches!(output_mode.as_str(), "content") {
                        // Add context lines
                        let start = i.saturating_sub(before);
                        let end = (i + 1 + after).min(lines.len());

                        let rel = entry.relative.as_path();

                        for (j, line) in lines.iter().enumerate().take(end).skip(start) {
                            let prefix = if j == i { ">" } else { " " };
                            results.push(format!("{}:{j}:{prefix} {}", rel.display(), line));
                        }
                    }
                }

                if head_limit > 0 && results.len() >= head_limit {
                    // Both modes stop here: the old check only broke the
                    // inner line loop in content mode, so a `head_limit`
                    // of 20 over 2000 matching files returned thousands of
                    // lines (every later file still appended at least one
                    // match plus its context) until the executor's 1 MiB
                    // cap truncated.
                    break;
                }
            }

            if file_matched && matches!(output_mode.as_str(), "files_with_matches") {
                results.push(entry.relative.display().to_string());
            }

            if file_matched && matches!(output_mode.as_str(), "count") {
                let count = regex.find_iter(&content).count();
                results.push(format!("{}:{count}", entry.relative.display()));
            }

            if head_limit > 0 && results.len() >= head_limit {
                break;
            }
        }

        let mut output = results.join("\n");
        if head_limit > 0 && results.len() >= head_limit {
            let _ = write!(output, "\n\n... (truncated to {head_limit} results)");
        }

        Ok(ToolOutput {
            output,
            is_display: true,
            images: Vec::new(),
        })
    }
}

fn extract_string(args: &serde_json::Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(serde_json::Value::as_str)
        .map(String::from)
        .ok_or_else(|| ToolError::InvalidInput {
            message: format!("missing required field: {key}"),
        })
}

fn extract_string_opt(args: &serde_json::Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str()).map(String::from)
}

fn extract_number(args: &serde_json::Value, key: &str) -> Option<i64> {
    args.get(key).and_then(serde_json::Value::as_i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ExecutionContext;
    use crate::tool::ToolContext;
    use std::path::Path;

    fn test_ctx(cwd: &Path) -> ToolContext<'_> {
        ToolContext::new(ExecutionContext::Normal, cwd)
    }

    fn grep_input(pattern: &str, args: serde_json::Value) -> ToolInput {
        let mut map = serde_json::Map::new();
        map.insert("pattern".into(), serde_json::json!(pattern));
        if let serde_json::Value::Object(extra) = args {
            for (k, v) in extra {
                map.insert(k, v);
            }
        }
        ToolInput {
            call_id: "1".into(),
            name: "Grep".into(),
            arguments: serde_json::Value::Object(map),
        }
    }

    /// `head_limit` counts in both modes: the old check only broke the
    /// inner line loop in content mode, so 20 results over 2000 matching
    /// files returned thousands of lines.
    #[tokio::test]
    async fn head_limit_bounds_content_mode() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..30 {
            std::fs::write(tmp.path().join(format!("f{i}.txt")), "needle here\n").unwrap();
        }

        let input = grep_input(
            "needle",
            serde_json::json!({"output_mode": "content", "head_limit": 5}),
        );
        let output = GrepTool.execute(input, test_ctx(tmp.path())).await.unwrap();
        // Result lines (those naming a file) are bounded by head_limit; the
        // only extra line is the truncation note.
        let result_lines: Vec<&str> = output
            .output
            .lines()
            .filter(|line| line.contains("needle"))
            .collect();
        assert!(
            result_lines.len() <= 5,
            "head_limit must bound content mode: {} result lines",
            result_lines.len()
        );
        assert!(output.output.contains("truncated"), "{}", output.output);
    }

    /// A relative `path` is judged against the session's working directory,
    /// not the process cwd: a session whose cwd is a subdirectory searched
    /// the wrong tree.
    #[tokio::test]
    async fn a_relative_path_resolves_against_the_session_cwd() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("subdir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("marker.txt"), "in subdir\n").unwrap();

        // Session cwd is the subdir; the pattern asks for the parent's
        // sibling — reachable only if `path` joins onto the session cwd.
        let input = grep_input(
            "in subdir",
            serde_json::json!({"path": ".", "output_mode": "files_with_matches"}),
        );
        let output = GrepTool.execute(input, test_ctx(&sub)).await.unwrap();
        assert!(
            output.output.contains("marker.txt"),
            "the relative path searched the session's cwd: {}",
            output.output
        );
    }

    #[tokio::test]
    async fn grep_pattern_match_single_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("test.txt"),
            "hello world\nfoo bar\nhello again",
        )
        .unwrap();

        let output = GrepTool
            .execute(
                grep_input(
                    "hello",
                    serde_json::json!({ "path": tmp.path().to_str().unwrap() }),
                ),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert!(output.output.contains("hello world"));
        assert!(output.output.contains("hello again"));
    }

    #[tokio::test]
    async fn grep_files_with_matches_mode() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "match here").unwrap();
        std::fs::write(tmp.path().join("b.txt"), "nothing here").unwrap();
        std::fs::write(tmp.path().join("c.txt"), "another match").unwrap();

        let output = GrepTool
            .execute(
                grep_input(
                    "match",
                    serde_json::json!({
                        "path": tmp.path().to_str().unwrap(),
                        "output_mode": "files_with_matches"
                    }),
                ),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert!(output.output.contains("a.txt"));
        assert!(output.output.contains("c.txt"));
        assert!(!output.output.contains("b.txt"));
    }

    #[tokio::test]
    async fn grep_count_mode() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("test.txt"), "x\nx\ny\nx").unwrap();

        let output = GrepTool
            .execute(
                grep_input(
                    "x",
                    serde_json::json!({
                        "path": tmp.path().to_str().unwrap(),
                        "output_mode": "count"
                    }),
                ),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert!(output.output.contains(":3"));
    }

    #[tokio::test]
    async fn grep_context_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let content = "line1\nline2\nTARGET\nline4\nline5";
        std::fs::write(tmp.path().join("test.txt"), content).unwrap();

        let output = GrepTool
            .execute(
                grep_input(
                    "TARGET",
                    serde_json::json!({
                        "path": tmp.path().to_str().unwrap(),
                        "-B": 1,
                        "-A": 1
                    }),
                ),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert!(output.output.contains("line2"));
        assert!(output.output.contains("TARGET"));
        assert!(output.output.contains("line4"));
    }

    #[tokio::test]
    async fn grep_head_limit_truncation() {
        let tmp = tempfile::tempdir().unwrap();
        let content = (0..50)
            .map(|i| format!("line {i} test"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(tmp.path().join("test.txt"), &content).unwrap();

        let output = GrepTool
            .execute(
                grep_input(
                    "test",
                    serde_json::json!({
                        "path": tmp.path().to_str().unwrap(),
                        "head_limit": 5
                    }),
                ),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert!(output.output.contains("truncated"));
        let match_lines = output
            .output
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with("..."))
            .count();
        assert_eq!(match_lines, 5);
    }

    #[tokio::test]
    async fn grep_no_matches() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("test.txt"), "hello world").unwrap();

        let output = GrepTool
            .execute(
                grep_input(
                    "notfound",
                    serde_json::json!({
                        "path": tmp.path().to_str().unwrap(),
                    }),
                ),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert!(output.output.is_empty());
    }
}
