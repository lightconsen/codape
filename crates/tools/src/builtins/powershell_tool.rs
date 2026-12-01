//! PowerShell tool — shell command execution for Windows platform.

use std::time::Duration;

use crate::context::{ToolError, ToolOutput};
use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolInput, ToolTier};
use async_trait::async_trait;

/// Default timeout in seconds.
const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Maximum timeout in seconds.
const MAX_TIMEOUT_SECS: u64 = 600;

/// Maximum output size in bytes before truncation.
const MAX_OUTPUT_BYTES: usize = 50000;

/// Execute PowerShell commands with timeout control.
#[derive(Debug)]
pub struct PowerShellTool;

#[async_trait]
impl Tool for PowerShellTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "PowerShell".into(),
            tier: ToolTier::Baseline,
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["command"],
                "properties": {
                    "command": { "type": "string" },
                    "timeout": { "type": "number", "description": "Timeout in seconds (default 60, max 600)" },
                    "run_in_background": { "type": "boolean", "description": "Run command in background" }
                }
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "exit_code": { "type": "number" },
                    "stdout": { "type": "string" },
                    "stderr": { "type": "string" }
                }
            }),
            requires_approval: false,
            is_enabled: true,
            is_read_only: false,
            // Same reasoning as Bash: two PowerShell calls in one batch must
            // not interleave.
            is_concurrency_safe: false,
            interrupt_behavior: crate::tool::InterruptBehavior::RunToCompletion,
        }
    }

    fn capabilities(&self) -> crate::tool::ToolCapabilities {
        crate::tool::ToolCapabilities {
            permission_class: Some(codape_core::permissions::ToolPermissionClass {
                dangerous: true,
                read_only: false,
                edits_paths: false,
            }),
            // Permission rules match the command, exactly as for Bash.
            rule_content_field: Some(crate::tool::RuleContentField::Scalar("command")),
            // As in Bash, the call's own `timeout` governs the call.
            self_managed_timeout: true,
            ..crate::tool::ToolCapabilities::default()
        }
    }

    async fn execute(
        &self,
        input: ToolInput,
        ctx: ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        use std::fmt::Write as _;

        let command = extract_string(&input.arguments, "command")?;
        let default_timeout = i64::try_from(DEFAULT_TIMEOUT_SECS).unwrap_or(i64::MAX);
        let max_timeout = i64::try_from(MAX_TIMEOUT_SECS).unwrap_or(i64::MAX);
        let timeout_secs = extract_number(&input.arguments, "timeout")
            .unwrap_or(default_timeout)
            .clamp(1, max_timeout);
        let timeout_secs = u64::try_from(timeout_secs).unwrap_or(0);

        // Build under the session's sandbox policy, exactly as the Bash tool
        // does. This used to spawn `pwsh` directly and never look at
        // `ctx.extra["sandbox_config"]` — so on Windows, where this *is* the
        // shell tool, a command ran with no Job Object and no confinement at
        // all, while the dispatcher had handed over a policy that nothing read.
        //
        // The helper also refuses a `pwsh` that resolves inside the working
        // directory: a checkout that ships one would otherwise choose what
        // "run PowerShell" means.
        let (mut cmd, sandbox_handle) = crate::sandbox_shell::sandboxed_shell(
            &ctx,
            "pwsh",
            &["-NoProfile", "-NonInteractive", "-Command", &command],
        )?;

        // The shell is not a provider client, so it is given no way to read
        // this session's credentials out of the environment it inherits.
        for key in codape_core::sandbox::credential_scrub_keys() {
            cmd.env_remove(key);
        }
        crate::sandbox_shell::sanitize_shell_env(&mut cmd, ctx.cwd);

        // Spawned rather than `output()`ed because Windows has to place the
        // child in its Job Object after it exists.
        let result = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let child = cmd.spawn().map_err(ToolError::Io)?;
            crate::sandbox_shell::finish_spawn(sandbox_handle.as_ref(), &child)?;
            child.wait_with_output().await.map_err(ToolError::Io)
        })
        .await
        .map_err(|_| ToolError::Timeout {
            timeout: Duration::from_secs(timeout_secs),
        })??;

        let exit_code = result.status.code().unwrap_or(-1);
        let mut stdout = String::from_utf8_lossy(&result.stdout).to_string();
        let mut stderr = String::from_utf8_lossy(&result.stderr).to_string();

        let mut output = String::new();

        truncate_stream(&mut stdout);
        truncate_stream(&mut stderr);

        if !stdout.is_empty() {
            output.push_str(&stdout);
        }
        if !stderr.is_empty() {
            if !output.is_empty() {
                output.push_str("\n--- stderr ---\n");
            }
            output.push_str(&stderr);
        }

        let _ = write!(output, "\n\n[Exit code: {exit_code}]");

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

fn extract_number(args: &serde_json::Value, key: &str) -> Option<i64> {
    args.get(key).and_then(serde_json::Value::as_i64)
}

/// Cap one captured stream at `MAX_OUTPUT_BYTES` on a character boundary.
///
/// `String::truncate` panics when the limit lands inside a multi-byte
/// character, and the release profile aborts on panic — so a single CJK
/// character in the output would kill the whole process.
fn truncate_stream(stream: &mut String) {
    if stream.len() > MAX_OUTPUT_BYTES {
        codape_core::text_utils::truncate_string_on_char_boundary(stream, MAX_OUTPUT_BYTES);
        stream.push_str("\n\n... (truncated)");
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use crate::context::ExecutionContext;
    use crate::tool::ToolContext;
    use std::path::Path;

    fn test_ctx(cwd: &Path) -> ToolContext<'_> {
        ToolContext::new(ExecutionContext::Normal, cwd)
    }

    fn ps_input(command: &str) -> ToolInput {
        ToolInput {
            call_id: "1".into(),
            name: "PowerShell".into(),
            arguments: serde_json::json!({ "command": command }),
        }
    }

    #[tokio::test]
    async fn descriptor_is_baseline() {
        let desc = PowerShellTool.descriptor();
        assert_eq!(desc.name, "PowerShell");
        assert!(matches!(desc.tier, ToolTier::Baseline));
        assert!(!desc.is_read_only);
        // Two PowerShell calls in one batch must not interleave; the
        // scheduler runs the second as a barrier.
        assert!(!desc.is_concurrency_safe);
    }

    #[test]
    fn extract_string_returns_error_for_missing_key() {
        let result = extract_string(&serde_json::json!({}), "command");
        assert!(result.is_err());
    }

    #[test]
    fn extract_number_returns_none_for_missing_key() {
        assert!(extract_number(&serde_json::json!({}), "timeout").is_none());
    }

    #[test]
    fn extract_number_parses_value() {
        assert_eq!(
            extract_number(&serde_json::json!({ "timeout": 30 }), "timeout"),
            Some(30)
        );
    }

    #[test]
    fn truncate_stream_does_not_panic_on_multibyte_boundary() {
        // 超过 MAX_OUTPUT_BYTES，且第 50000 字节落在汉字中间。
        let mut s = "汉".repeat(20_000);
        truncate_stream(&mut s);
        assert!(s.ends_with("... (truncated)"));
        assert!(s.len() <= MAX_OUTPUT_BYTES + "\n\n... (truncated)".len());
    }

    #[test]
    fn truncate_stream_leaves_short_output_alone() {
        let mut s = "short output".to_string();
        truncate_stream(&mut s);
        assert_eq!(s, "short output");
    }
}
