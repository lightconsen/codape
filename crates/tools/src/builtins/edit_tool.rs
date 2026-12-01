//! Edit tool — exact string replacement in files.

use crate::context::{ToolError, ToolOutput};
use crate::tool::{Tool, ToolCapabilities, ToolContext, ToolDescriptor, ToolInput, ToolTier};
use async_trait::async_trait;
use std::io::{Read as _, Seek, SeekFrom};

/// Lines of context shown either side of the edited region.
const EXCERPT_CONTEXT_LINES: usize = 3;

/// Largest excerpt returned with an edit.
///
/// The point of the excerpt is to let the model confirm its own edit without a
/// second `Read`; it does not need the whole file for that. A cap keeps a large
/// replacement from turning one edit into a 300 KB observation.
const MAX_EXCERPT_CHARS: usize = 4_000;

/// Edit file contents with exact string replacement.
#[derive(Debug)]
pub struct EditTool;

/// The region an edit touched, with a few lines either side.
///
/// `start_line` is the zero-based line of the first replaced character in the
/// *old* content — everything before it is unchanged, so the same index lands
/// on the edit in the new content. `block_lines` is how many lines the new
/// text occupies, so the window covers the replacement and not just its first
/// line.
fn excerpt_around(content: &str, start_line: usize, block_lines: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let from = start_line.saturating_sub(EXCERPT_CONTEXT_LINES);
    let to = (start_line + block_lines.max(1) + EXCERPT_CONTEXT_LINES).min(lines.len());
    if from >= to {
        return String::new();
    }

    let mut text = lines[from..to].join("\n");
    let omitted_before = from > 0;
    let omitted_after = to < lines.len();

    if text.chars().count() > MAX_EXCERPT_CHARS {
        let clipped: String = text.chars().take(MAX_EXCERPT_CHARS).collect();
        text = format!("{clipped}\n... (excerpt truncated)");
    }
    if omitted_before {
        text.insert_str(0, "...\n");
    }
    if omitted_after {
        text.push_str("\n...");
    }
    text
}

#[async_trait]
impl Tool for EditTool {
    fn description(&self) -> Option<&'static str> {
        Some(
            "Replaces an exact string in a file. `old_string` must match the file byte for byte \
             and must be unique unless `replace_all` is set, so include enough surrounding \
             text to identify one site. Read the file first: editing text you have not seen is \
             a guess.",
        )
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "Edit".into(),
            tier: ToolTier::Baseline,
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["file_path", "old_string", "new_string"],
                "properties": {
                    "file_path": { "type": "string" },
                    "old_string": { "type": "string" },
                    "new_string": { "type": "string" },
                    "replace_all": { "type": "boolean", "description": "Replace all occurrences (default false)" }
                }
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "replacements": { "type": "number" }
                }
            }),
            requires_approval: false,
            is_enabled: true,
            is_read_only: false,
            is_concurrency_safe: false,
            interrupt_behavior: crate::tool::InterruptBehavior::RunToCompletion,
        }
    }

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            permission_class: Some(codape_core::permissions::ToolPermissionClass {
                dangerous: true,
                read_only: false,
                edits_paths: true,
            }),
            ..ToolCapabilities::default()
        }
    }

    async fn execute(
        &self,
        input: ToolInput,
        ctx: ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let file_path = extract_string(&input.arguments, "file_path")?;
        let old_string = extract_string(&input.arguments, "old_string")?;
        let new_string = extract_string(&input.arguments, "new_string")?;
        let replace_all = input
            .arguments
            .get("replace_all")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

        let path = resolve_path(&file_path, ctx.cwd);
        let path_buf = std::path::PathBuf::from(&path);

        // Enforce sandbox path restrictions if a config is present
        if let Some(config) = ctx
            .extra
            .get("sandbox_config")
            .and_then(|v| v.downcast_ref::<codape_core::sandbox::SandboxConfig>())
        {
            let allowed_read = &config.allowed_read_paths;
            let allowed_write = &config.allowed_write_paths;
            if !crate::sandbox_policy::is_path_allowed(&path_buf, allowed_read) {
                return Err(ToolError::PermissionDenied {
                    name: "Edit".into(),
                });
            }
            if !crate::sandbox_policy::is_path_allowed(&path_buf, allowed_write) {
                return Err(ToolError::PermissionDenied {
                    name: "Edit".into(),
                });
            }
        }

        let mut verified = crate::verified_fs::open_read_write(&path_buf, &ctx)?;
        let actual = verified.path.clone();
        if let Some(config) = ctx
            .extra
            .get("sandbox_config")
            .and_then(|value| value.downcast_ref::<codape_core::sandbox::SandboxConfig>())
            && (!crate::sandbox_policy::is_path_allowed(&actual, &config.allowed_read_paths)
                || !crate::sandbox_policy::is_path_allowed(&actual, &config.allowed_write_paths))
        {
            return Err(ToolError::PermissionDenied {
                name: "Edit".into(),
            });
        }
        let mut content = String::new();
        verified
            .file
            .read_to_string(&mut content)
            .map_err(|e| ToolError::InvalidInput {
                message: format!("failed to read file: {e}"),
            })?;
        verified
            .file
            .seek(SeekFrom::Start(0))
            .map_err(|e| ToolError::InvalidInput {
                message: format!("failed to seek file: {e}"),
            })?;

        // An empty `old_string` matches every inter-character gap:
        // `matches("")` is `len + 1`, and `replace_all` then splices
        // `new_string` between every character of the file. The model means
        // "create this file" — which the Write tool owns — or it means
        // "append" — which the current content makes expressible without
        // the gap trick. Either way this call is a refusal, not a clobber.
        if old_string.is_empty() {
            return Err(ToolError::InvalidInput {
                message: "old_string must not be empty: to create a file use Write, \
                          to append pass the existing tail of the file as old_string"
                    .into(),
            });
        }

        let count = content.matches(&old_string).count();
        if count == 0 {
            return Err(ToolError::InvalidInput {
                message: format!("old_string not found in {path}"),
            });
        }
        if count > 1 && !replace_all {
            return Err(ToolError::InvalidInput {
                message: format!(
                    "old_string appears {count} times, use replace_all to replace all occurrences"
                ),
            });
        }

        // Line endings are matched the way the file actually carries them: a
        // model that writes `\n` against a CRLF file used to find nothing
        // and give up, though the edit itself was perfectly expressible.
        let (content, old_string, new_string) =
            if content.contains("\r\n") && !old_string.contains('\r') {
                (
                    content,
                    old_string.replace('\n', "\r\n"),
                    new_string.replace('\n', "\r\n"),
                )
            } else {
                (content, old_string, new_string)
            };

        let new_content = if replace_all {
            content.replace(&old_string, &new_string)
        } else {
            content.replacen(&old_string, &new_string, 1)
        };

        // Where the edit landed, for the excerpt: the first replaced character
        // sits on the same line number in the old and the new content, because
        // everything ahead of it is unchanged.
        let start_line = content
            .find(&old_string)
            .map_or(0, |offset| content[..offset].matches('\n').count());
        let block_lines = new_string.lines().count();

        // Snapshot the current content so `/rewind` can undo this edit.
        if let Some(store) = crate::tool::checkpoint_store_from(&ctx) {
            store.snapshot(&input.call_id, &actual);
        }

        // Atomic replace, not in-place truncation: the old write truncated
        // first, so a failure after `set_len(0)` — ENOSPC, a kill — left the
        // file empty with the edit lost.
        crate::verified_fs::atomic_replace(&verified, new_content.as_bytes())?;

        // The model has not seen the file since it edited it, and a bare
        // "Replaced 1 occurrence" tells it nothing about whether the change
        // reads right. Half of a measured Codape run's edits were followed by
        // the model reading the same file back to find out; the excerpt makes
        // that second call unnecessary.
        let excerpt = excerpt_around(&new_content, start_line, block_lines);
        let mut output = format!("Replaced {count} occurrence(s) of old_string in {path}");
        if !excerpt.is_empty() {
            output.push_str("\n\n");
            output.push_str(&excerpt);
        }
        output.push_str(
            "\n\n(these lines are the current file content around the edit — \
             no need to Read the file back)",
        );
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

fn resolve_path(file_path: &str, cwd: &std::path::Path) -> String {
    let path = std::path::PathBuf::from(file_path);
    if path.is_absolute() {
        file_path.to_string()
    } else {
        cwd.join(&path).to_string_lossy().to_string()
    }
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

    fn edit_input(file_path: &str, old: &str, new: &str, replace_all: bool) -> ToolInput {
        ToolInput {
            call_id: "1".into(),
            name: "Edit".into(),
            arguments: serde_json::json!({
                "file_path": file_path,
                "old_string": old,
                "new_string": new,
                "replace_all": replace_all
            }),
        }
    }

    #[tokio::test]
    async fn single_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("test.txt"), "hello world foo").unwrap();

        let output = EditTool
            .execute(
                edit_input("test.txt", "hello", "hi", false),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert!(output.output.contains("Replaced 1 occurrence"));
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("test.txt")).unwrap(),
            "hi world foo"
        );
    }

    #[tokio::test]
    async fn replace_all() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("test.txt"), "foo bar foo").unwrap();

        let _ = EditTool
            .execute(
                edit_input("test.txt", "foo", "baz", true),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("test.txt")).unwrap(),
            "baz bar baz"
        );
    }

    #[tokio::test]
    async fn non_unique_error() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("test.txt"), "dup dup dup").unwrap();

        let result = EditTool
            .execute(
                edit_input("test.txt", "dup", "new", false),
                test_ctx(tmp.path()),
            )
            .await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("3 times"));
        assert!(msg.contains("replace_all"));
    }

    #[tokio::test]
    async fn file_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let result = EditTool
            .execute(
                edit_input("nope.txt", "old", "new", false),
                test_ctx(tmp.path()),
            )
            .await;
        assert!(result.is_err());
    }

    /// The empty-old_string shape: `matches("")` counts len+1 and
    /// `replace_all` splices `new_string` between every character — the file
    /// was destroyed, then written non-atomically. It is a refusal now.
    #[tokio::test]
    async fn empty_old_string_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("test.txt"), "keep this").unwrap();

        let result = EditTool
            .execute(
                edit_input("test.txt", "", "clobber", true),
                test_ctx(tmp.path()),
            )
            .await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("old_string must not be empty")
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("test.txt")).unwrap(),
            "keep this",
            "the file is untouched"
        );
    }

    /// A `\n`-written edit against a CRLF file used to report "not found":
    /// the matcher now normalizes to the file's line endings.
    #[tokio::test]
    async fn crlf_files_match_lf_written_edits() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("crlf.txt"), "line one\r\nline two\r\n").unwrap();

        let output = EditTool
            .execute(
                edit_input("crlf.txt", "line two", "line two (edited)", false),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert!(output.output.contains("(edited)"), "{}", output.output);

        let content = std::fs::read_to_string(tmp.path().join("crlf.txt")).unwrap();
        assert!(content.contains("line two (edited)\r\n"), "{content:?}");
        assert!(
            !content.contains("line two\r\nline two (edited)"),
            "the replacement matched the CRLF spelling, not a spliced LF: {content:?}"
        );
    }

    #[tokio::test]
    async fn old_string_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("test.txt"), "hello").unwrap();

        let result = EditTool
            .execute(
                edit_input("test.txt", "world", "new", false),
                test_ctx(tmp.path()),
            )
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not found"));
    }

    #[tokio::test]
    async fn no_op_when_strings_equal() {
        let tmp = tempfile::tempdir().unwrap();
        let original = "same content";
        std::fs::write(tmp.path().join("test.txt"), original).unwrap();

        let output = EditTool
            .execute(
                edit_input("test.txt", "same", "same", false),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();
        assert!(output.output.contains("Replaced 1"));
        // Content unchanged (but file was written)
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("test.txt")).unwrap(),
            "same content"
        );
    }

    /// The edit returns the region it touched, so confirming it does not cost
    /// a second `Read`. Both directions of context are shown, and the answer
    /// says a read-back is not needed.
    #[tokio::test]
    async fn the_answer_shows_the_edited_region() {
        let tmp = tempfile::tempdir().unwrap();
        let body: String = (1..=20).fold(String::new(), |mut all, n| {
            use std::fmt::Write as _;
            let _ = writeln!(all, "line {n}");
            all
        });
        std::fs::write(tmp.path().join("f.txt"), &body).unwrap();

        let output = EditTool
            .execute(
                edit_input("f.txt", "line 10", "LINE TEN", false),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();

        assert!(
            output.output.contains("Replaced 1 occurrence"),
            "{}",
            output.output
        );
        assert!(
            output.output.contains("LINE TEN"),
            "the new text: {}",
            output.output
        );
        // Three lines either side: line 7 through line 13.
        assert!(output.output.contains("line 7"), "{}", output.output);
        assert!(output.output.contains("line 13"), "{}", output.output);
        assert!(
            !output.output.contains("line 1\n"),
            "line 1 is too far away: {}",
            output.output
        );
        assert!(
            !output.output.contains("line 20"),
            "line 20 is too far away: {}",
            output.output
        );
        assert!(
            output.output.contains("no need to Read the file back"),
            "{}",
            output.output
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("f.txt")).unwrap(),
            body.replace("line 10", "LINE TEN")
        );
    }

    /// A replacement longer than the file's own lines still shows the whole
    /// inserted block, not just its first line.
    #[tokio::test]
    async fn a_multiline_replacement_is_covered_by_the_excerpt() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), "a\nREPLACE\nz\n").unwrap();

        let output = EditTool
            .execute(
                edit_input("f.txt", "REPLACE", "one\ntwo\nthree\nfour", false),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();

        for line in ["one", "two", "three", "four"] {
            assert!(
                output.output.contains(line),
                "{line} missing: {}",
                output.output
            );
        }
    }

    /// A whole-file replacement is bounded: the excerpt is a window, not the
    /// file.
    #[tokio::test]
    async fn a_huge_replacement_does_not_return_the_whole_file() {
        let tmp = tempfile::tempdir().unwrap();
        let big = "x".repeat(50_000);
        std::fs::write(tmp.path().join("f.txt"), "stub\n").unwrap();

        let output = EditTool
            .execute(
                edit_input("f.txt", "stub", &big, false),
                test_ctx(tmp.path()),
            )
            .await
            .unwrap();

        assert!(
            output.output.len() < MAX_EXCERPT_CHARS + 1_000,
            "the excerpt is {} bytes",
            output.output.len()
        );
        assert!(
            output.output.contains("excerpt truncated"),
            "{}",
            &output.output[..200]
        );
    }
}
