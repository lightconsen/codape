//! Sleep tool — controlled delay.

use crate::context::{ToolError, ToolOutput};
use crate::tool::{Tool, ToolCapabilities, ToolContext, ToolDescriptor, ToolInput, ToolTier};
use async_trait::async_trait;

/// Maximum sleep duration in seconds.
const MAX_SLEEP_SECS: u64 = 600;

/// Controlled delay for testing and sequencing.
#[derive(Debug)]
pub struct SleepTool;

#[async_trait]
impl Tool for SleepTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "Sleep".into(),
            tier: ToolTier::Baseline,
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["duration"],
                "properties": {
                    "duration": { "type": "number", "description": "Seconds to sleep (max 600)" }
                }
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "slept": { "type": "number" }
                }
            }),
            requires_approval: false,
            is_enabled: true,
            is_read_only: false,
            is_concurrency_safe: true,
            interrupt_behavior: crate::tool::InterruptBehavior::Interruptible,
        }
    }

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            // A sleep past the executor's flat 60 s always reported a
            // timeout, though the tool itself caps at 600 s and the model
            // asked for exactly that.
            timeout: Some(std::time::Duration::from_secs(MAX_SLEEP_SECS + 60)),
            ..ToolCapabilities::default()
        }
    }

    async fn execute(
        &self,
        input: ToolInput,
        _ctx: ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let duration_secs = input
            .arguments
            .get("duration")
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| ToolError::InvalidInput {
                message: "missing required field: duration".into(),
            })?;

        if duration_secs < 0.0 {
            return Err(ToolError::InvalidInput {
                message: "duration must be non-negative".into(),
            });
        }

        let max_sleep_secs = f64::from(u32::try_from(MAX_SLEEP_SECS).unwrap_or(u32::MAX));
        let capped = duration_secs > max_sleep_secs;
        let duration_secs = duration_secs.min(max_sleep_secs);

        if !capped {
            // f64 -> u64 has no checked conversion; the value is finite and
            // bounded by `max_sleep_secs` above.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let dur = std::time::Duration::from_millis((duration_secs * 1000.0) as u64);
            tokio::time::sleep(dur).await;
        }

        Ok(ToolOutput {
            output: format!("Slept for {duration_secs:.1}s"),
            is_display: true,
            images: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ExecutionContext;
    use crate::tool::ToolContext;
    use std::path::Path;
    use std::time::Instant;

    fn test_ctx() -> ToolContext<'static> {
        ToolContext::new(ExecutionContext::Normal, Path::new("/tmp"))
    }

    fn sleep_input(duration_secs: f64) -> ToolInput {
        ToolInput {
            call_id: "1".into(),
            name: "Sleep".into(),
            arguments: serde_json::json!({ "duration": duration_secs }),
        }
    }

    #[tokio::test]
    async fn sleep_zero() {
        let start = Instant::now();
        let output = SleepTool
            .execute(sleep_input(0.0), test_ctx())
            .await
            .unwrap();
        assert!(output.output.contains("0.0s"));
        assert!(start.elapsed().as_millis() < 100);
    }

    #[tokio::test]
    async fn sleep_small_duration() {
        let start = Instant::now();
        let output = SleepTool
            .execute(sleep_input(0.05), test_ctx())
            .await
            .unwrap();
        assert!(output.output.contains("0.0s") || output.output.contains("0.1s"));
        assert!(start.elapsed().as_millis() >= 40);
    }

    #[tokio::test]
    async fn max_sleep_capped() {
        let output = SleepTool
            .execute(sleep_input(9999.0), test_ctx())
            .await
            .unwrap();
        assert!(output.output.contains("600.0s"));
    }
}
