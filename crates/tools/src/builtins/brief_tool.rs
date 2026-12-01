//! Brief tool — generate a session/task summary.

use crate::context::{ToolError, ToolOutput};
use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolInput, ToolTier};
use async_trait::async_trait;
use codape_core::types::MessageContent;

/// Generate a session or task summary from recent messages.
#[derive(Debug)]
pub struct BriefTool;

#[async_trait]
impl Tool for BriefTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "Brief".into(),
            tier: ToolTier::Baseline,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session ID to summarize" }
                }
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "summary": { "type": "string" }
                }
            }),
            requires_approval: false,
            is_enabled: true,
            is_read_only: true,
            is_concurrency_safe: true,
            interrupt_behavior: crate::tool::InterruptBehavior::RunToCompletion,
        }
    }

    async fn execute(
        &self,
        input: ToolInput,
        ctx: ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let session_id =
            extract_string_opt(&input.arguments, "session_id").unwrap_or_else(|| "current".into());

        let transcript_dir = ctx.cwd.join(".codape/transcripts");
        let store = codape_memory::transcript::TranscriptStore::new(transcript_dir);

        let messages = store
            .read_all(&session_id)
            .map_err(|e| ToolError::InvalidInput {
                message: format!("failed to read transcript: {e}"),
            })?;

        let summary = generate_summary(&session_id, &messages);

        Ok(ToolOutput {
            output: summary,
            is_display: true,
            images: Vec::new(),
        })
    }
}

fn extract_string_opt(args: &serde_json::Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str()).map(String::from)
}

fn generate_summary(session_id: &str, messages: &[codape_core::types::Message]) -> String {
    use std::fmt::Write as _;

    if messages.is_empty() {
        return format!("No messages found for session '{session_id}'.");
    }

    let total = messages.len();
    let user_count = messages
        .iter()
        .filter(|m| matches!(m.role, codape_core::types::Role::User))
        .count();
    let assistant_count = messages
        .iter()
        .filter(|m| matches!(m.role, codape_core::types::Role::Assistant))
        .count();
    let tool_count = messages
        .iter()
        .filter(|m| matches!(m.role, codape_core::types::Role::Tool))
        .count();
    let compact_count = messages.iter().filter(|m| is_compact_boundary(m)).count();

    let preview = messages
        .iter()
        .rev()
        .find(|m| matches!(m.role, codape_core::types::Role::User))
        .and_then(|m| match &m.content {
            MessageContent::Text(t) => {
                let t = t.trim();
                let preview = if t.len() > 80 {
                    codape_core::text_utils::truncate_on_char_boundary(t, 77)
                } else {
                    t
                };
                Some(preview.to_string())
            }
            _ => None,
        });

    let mut output = format!("Session Brief: {session_id}\n");
    let _ = writeln!(output, "Total messages: {total}");
    let _ = writeln!(
        output,
        "  User: {user_count} | Assistant: {assistant_count} | Tool: {tool_count}"
    );
    if compact_count > 0 {
        let _ = writeln!(output, "  Compactions: {compact_count}");
    }
    if let Some(p) = preview {
        let _ = write!(output, "Last user message: {p}...");
    }

    output
}

fn is_compact_boundary(msg: &codape_core::types::Message) -> bool {
    matches!(&msg.content, MessageContent::Text(t) if t.contains("<codape_compact_boundary>"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ExecutionContext;
    use crate::tool::ToolContext;
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;

    fn test_ctx() -> ToolContext<'static> {
        ToolContext {
            elicit_tx: None,
            path_verifier: None,
            execution_context: ExecutionContext::Normal,
            cwd: Path::new("/tmp"),
            extra: Arc::new(HashMap::new()),
        }
    }

    #[tokio::test]
    async fn brief_returns_summary() {
        let output = BriefTool
            .execute(
                ToolInput {
                    call_id: "1".into(),
                    name: "Brief".into(),
                    arguments: serde_json::json!({}),
                },
                test_ctx(),
            )
            .await
            .unwrap();
        assert!(output.output.contains("No messages found"));
    }

    #[tokio::test]
    async fn brief_with_session_id() {
        let output = BriefTool
            .execute(
                ToolInput {
                    call_id: "1".into(),
                    name: "Brief".into(),
                    arguments: serde_json::json!({ "session_id": "abc-123" }),
                },
                test_ctx(),
            )
            .await
            .unwrap();
        assert!(output.output.contains("abc-123"));
    }

    #[tokio::test]
    async fn brief_preview_does_not_panic_on_multibyte_user_message() {
        let tmp = tempfile::tempdir().unwrap();
        let transcript_dir = tmp.path().join(".codape/transcripts");
        std::fs::create_dir_all(&transcript_dir).unwrap();

        // 30 个汉字 = 90 字节 > 80，字节下标 77 落在多字节字符中间；
        // 按字节切片会 panic（release 下 abort 整个进程）。
        let long_cjk = "汉".repeat(30);
        let store = codape_memory::transcript::TranscriptStore::new(transcript_dir);
        store
            .append("sess_cjk", &codape_core::types::Message::user(&long_cjk))
            .unwrap();

        let ctx = ToolContext {
            elicit_tx: None,
            path_verifier: None,
            execution_context: ExecutionContext::Normal,
            cwd: tmp.path(),
            extra: Arc::new(HashMap::new()),
        };

        let output = BriefTool
            .execute(
                ToolInput {
                    call_id: "1".into(),
                    name: "Brief".into(),
                    arguments: serde_json::json!({ "session_id": "sess_cjk" }),
                },
                ctx,
            )
            .await
            .unwrap();
        assert!(output.output.contains('汉'));
    }

    #[tokio::test]
    async fn brief_reads_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let transcript_dir = tmp.path().join(".codape/transcripts");
        std::fs::create_dir_all(&transcript_dir).unwrap();

        let store = codape_memory::transcript::TranscriptStore::new(transcript_dir);
        store
            .append("sess_1", &codape_core::types::Message::user("hello world"))
            .unwrap();
        store
            .append(
                "sess_1",
                &codape_core::types::Message::assistant("hi there"),
            )
            .unwrap();

        let ctx = ToolContext {
            elicit_tx: None,
            path_verifier: None,
            execution_context: ExecutionContext::Normal,
            cwd: tmp.path(),
            extra: Arc::new(HashMap::new()),
        };

        let output = BriefTool
            .execute(
                ToolInput {
                    call_id: "1".into(),
                    name: "Brief".into(),
                    arguments: serde_json::json!({ "session_id": "sess_1" }),
                },
                ctx,
            )
            .await
            .unwrap();

        assert!(output.output.contains("Total messages: 2"));
        assert!(output.output.contains("User: 1"));
        assert!(output.output.contains("Assistant: 1"));
    }
}
