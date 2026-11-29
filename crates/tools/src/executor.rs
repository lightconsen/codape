//! Tool executor — dispatches tool calls with concurrency control and timeout.

use crate::context::{ToolError, ToolOutput};
use crate::tool::{Tool, ToolCapabilities, ToolContext, ToolDescriptor, ToolInput};
use crate::tool_cache::{ToolCache, ToolCacheConfig};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::timeout;

/// Configuration for the tool executor.
#[derive(Debug, Clone)]
pub struct ExecutionConfig {
    /// Default timeout for tool execution.
    pub default_timeout: Duration,
    /// Maximum number of concurrent tool executions.
    pub max_concurrent: usize,
    /// Whether to enforce sandbox restrictions for tool execution.
    pub sandbox_enabled: bool,
    /// Operator ceiling on output size, in characters.
    ///
    /// A tool's own tier ([`ToolCapabilities::max_result_size_chars`]) decides
    /// its cap; this only ever lowers it, so a tool that declares less is not
    /// silently given more. `Read` declares "no cap", and no cap means no cap —
    /// it is not lowered by this ceiling either.
    pub max_result_size_chars: usize,
    /// Cache configuration for tool results.
    pub cache_config: ToolCacheConfig,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            default_timeout: Duration::from_secs(60),
            max_concurrent: 4,
            sandbox_enabled: true,
            // The widest finite tier, so a tool that declares nothing keeps
            // exactly the flat cap it had before the ladder existed.
            max_result_size_chars: 1_048_576,
            cache_config: ToolCacheConfig::default(),
        }
    }
}

/// Executes tools with concurrency control, timeout, and result caching.
#[derive(Debug)]
pub struct ToolExecutor {
    config: ExecutionConfig,
    /// Per-tool-name locks for non-concurrency-safe tools.
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Optional global result cache for read-only tools.
    cache: Option<ToolCache>,
}

impl ToolExecutor {
    /// Create a new executor with the given config.
    #[must_use]
    pub fn new(config: ExecutionConfig) -> Self {
        let cache = if config.cache_config.enabled {
            Some(ToolCache::new(config.cache_config.clone()))
        } else {
            None
        };
        Self {
            config,
            locks: Mutex::new(HashMap::new()),
            cache,
        }
    }

    /// Return whether sandboxing is enabled.
    #[must_use]
    pub const fn sandbox_enabled(&self) -> bool {
        self.config.sandbox_enabled
    }

    /// Get or create a lock for a specific tool name.
    async fn get_lock(&self, tool_name: &str) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().await;
        locks
            .entry(tool_name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// The lock a call must hold while it runs, if any.
    ///
    /// Concurrency-safe tools take none. Everything else is serialized per
    /// tool name: two calls to the same non-safe tool never overlap, while
    /// two different non-safe tools still may.
    async fn call_lock(&self, desc: &ToolDescriptor) -> Option<Arc<Mutex<()>>> {
        if desc.is_concurrency_safe {
            None
        } else {
            Some(self.get_lock(&desc.name).await)
        }
    }

    /// Execute a single tool call.
    ///
    /// Respects the tool's concurrency safety flag:
    /// - Concurrency-safe tools may run in parallel
    /// - Non-safe tools are serialized per-tool-name
    ///
    /// Read-only results are cached and served from cache when possible.
    pub async fn execute_single(
        &self,
        tool: &dyn Tool,
        input: ToolInput,
        ctx: ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let desc = tool.descriptor();
        let lock = self.call_lock(&desc).await;
        let _guard = match &lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };

        run_tool_call(&desc, tool, &input, ctx, &self.config, self.cache.as_ref()).await
    }
}

/// The number of characters this tool may return, if any.
///
/// The tool's declared tier is the cap; the operator ceiling can only lower
/// it, never raise it. `None` means no cap at all.
fn output_cap(config: &ExecutionConfig, caps: ToolCapabilities) -> Option<usize> {
    caps.max_result_size_chars
        .chars()
        .map(|tier| tier.min(config.max_result_size_chars))
}

/// Truncate tool output to at most `cap` characters.
///
/// Counted in characters, not bytes. `String::truncate` takes a byte index and
/// panics when the cut lands inside a multi-byte character, which a byte-sized
/// cap hits as soon as the output is not ASCII; cutting on a character
/// boundary cannot. It also means the cap means the same thing for CJK output
/// as for English.
fn truncate_output(mut output: ToolOutput, cap: Option<usize>) -> ToolOutput {
    let Some(cap) = cap else {
        return output;
    };
    if let Some((byte_index, _)) = output.output.char_indices().nth(cap) {
        output.output.truncate(byte_index);
        output.output.push_str("\n... [truncated]");
    }
    output
}

/// Run one tool call to completion: timeout, truncation, result caching.
///
/// The caller is responsible for whatever serialization the descriptor calls
/// for; this is the part every entry point shares.
async fn run_tool_call(
    desc: &ToolDescriptor,
    tool: &dyn Tool,
    input: &ToolInput,
    ctx: ToolContext<'_>,
    config: &ExecutionConfig,
    cache: Option<&ToolCache>,
) -> Result<ToolOutput, ToolError> {
    // The tool's own declarations, read once: the executor no longer guesses a
    // size or a deadline for every tool alike.
    let capabilities = tool.capabilities();
    let cap = output_cap(config, capabilities);

    // Try cache for read-only tools. A tool whose answer moves on its own
    // (a poll of a running job) opts out: the same arguments would otherwise
    // keep returning the first look for the cache's whole lifetime.
    if desc.is_read_only
        && !capabilities.skip_result_cache
        && let Some(cache) = cache
        && let Some(cached) = cache.get(&desc.name, &input.arguments).await
    {
        return Ok(truncate_output(cached, cap));
    }

    let result = if capabilities.self_managed_timeout {
        // The shell tools read the call's own `timeout`; the executor's
        // default would cut a ten-minute command off at sixty seconds.
        tool.execute(input.clone(), ctx).await
    } else {
        // The deadline is the tool's own when it declares one — a sleep of
        // 600 s is not a timeout, it is the job — and the flat default
        // otherwise.
        let deadline = capabilities.timeout.unwrap_or(config.default_timeout);
        timeout(deadline, tool.execute(input.clone(), ctx))
            .await
            .map_err(|_| ToolError::Timeout { timeout: deadline })?
    };

    let result = result.map(|output| truncate_output(output, cap));

    // Cache successful read-only results
    if desc.is_read_only
        && !capabilities.skip_result_cache
        && let (Some(cache), Ok(output)) = (cache, &result)
    {
        cache
            .insert(&desc.name, &input.arguments, output.clone())
            .await;
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::{EchoTool, NoOpTool};
    use crate::tool::ToolContext;
    use crate::tool::ToolInput;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Records how many copies of itself were inside `execute` at once.
    struct OverlapProbe {
        name: &'static str,
        concurrency_safe: bool,
        inside: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        hold: Duration,
    }

    #[async_trait::async_trait]
    impl Tool for OverlapProbe {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: self.name.to_string(),
                tier: crate::tool::ToolTier::Baseline,
                input_schema: serde_json::json!({}),
                output_schema: serde_json::json!({}),
                requires_approval: false,
                is_enabled: true,
                is_read_only: false,
                is_concurrency_safe: self.concurrency_safe,
                interrupt_behavior: crate::tool::InterruptBehavior::RunToCompletion,
            }
        }

        async fn execute(
            &self,
            _input: ToolInput,
            _ctx: ToolContext<'_>,
        ) -> Result<ToolOutput, ToolError> {
            let now = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(self.hold).await;
            self.inside.fetch_sub(1, Ordering::SeqCst);
            Ok(ToolOutput {
                output: self.name.to_string(),
                is_display: false,
                images: Vec::new(),
            })
        }
    }

    fn probe(
        name: &'static str,
        concurrency_safe: bool,
        inside: &Arc<AtomicUsize>,
        peak: &Arc<AtomicUsize>,
    ) -> Arc<dyn Tool> {
        Arc::new(OverlapProbe {
            name,
            concurrency_safe,
            inside: Arc::clone(inside),
            peak: Arc::clone(peak),
            hold: Duration::from_millis(20),
        })
    }

    fn test_ctx() -> ToolContext<'static> {
        ToolContext::new(crate::context::ExecutionContext::Normal, Path::new("/tmp"))
    }

    fn test_input(msg: &str) -> ToolInput {
        ToolInput {
            call_id: "1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({"message": msg}),
        }
    }

    #[tokio::test]
    async fn execute_single_echo_tool() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let result = executor
            .execute_single(&EchoTool, test_input("hello"), test_ctx())
            .await
            .unwrap();
        assert_eq!(result.output, "hello");
    }

    #[tokio::test]
    async fn execute_single_noop_tool() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let result = executor
            .execute_single(&NoOpTool, test_input(""), test_ctx())
            .await
            .unwrap();
        assert!(result.output.is_empty());
    }

    #[tokio::test]
    async fn execute_single_serialises_non_concurrency_safe_tools() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let inside = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let first = probe("edit", false, &inside, &peak);
        let second = probe("edit", false, &inside, &peak);
        let (a, b) = tokio::join!(
            executor.execute_single(first.as_ref(), test_input("a"), test_ctx()),
            executor.execute_single(second.as_ref(), test_input("b"), test_ctx()),
        );

        assert!(a.is_ok() && b.is_ok());
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "execute_single let two calls to the same non-safe tool overlap"
        );
    }

    /// The other half of the contract: a concurrency-safe tool is not locked,
    /// so two calls overlap. Only the serial direction was asserted before,
    /// which left "safe tools may run in parallel" as a claim no test made.
    #[tokio::test]
    async fn execute_single_runs_concurrency_safe_tools_in_parallel() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let inside = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        // Same tool name on purpose: two calls to one safe tool must not be
        // serialized by the per-name lock the non-safe path takes.
        let first = probe("read", true, &inside, &peak);
        let second = probe("read", true, &inside, &peak);
        let (a, b) = tokio::join!(
            executor.execute_single(first.as_ref(), test_input("a"), test_ctx()),
            executor.execute_single(second.as_ref(), test_input("b"), test_ctx()),
        );

        assert!(a.is_ok() && b.is_ok());
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "two concurrency-safe calls did not overlap"
        );
    }

    /// Different non-safe tools are not serialized against each other: the
    /// lock is per tool name, so a slow `edit` must not block a `write`.
    #[tokio::test]
    async fn different_non_safe_tools_do_not_block_each_other() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let inside = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let edit = probe("edit", false, &inside, &peak);
        let write = probe("write", false, &inside, &peak);
        let (a, b) = tokio::join!(
            executor.execute_single(edit.as_ref(), test_input("a"), test_ctx()),
            executor.execute_single(write.as_ref(), test_input("b"), test_ctx()),
        );

        assert!(a.is_ok() && b.is_ok());
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "different non-safe tools were serialized together"
        );
    }

    /// Returns whatever it is told to, so a cap can be observed on the way out.
    struct CappedTool {
        caps: ToolCapabilities,
        output: String,
    }

    #[async_trait::async_trait]
    impl Tool for CappedTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "capped".into(),
                tier: crate::tool::ToolTier::Baseline,
                input_schema: serde_json::json!({}),
                output_schema: serde_json::json!({}),
                requires_approval: false,
                is_enabled: true,
                is_read_only: false,
                is_concurrency_safe: true,
                interrupt_behavior: crate::tool::InterruptBehavior::RunToCompletion,
            }
        }

        fn capabilities(&self) -> ToolCapabilities {
            self.caps
        }

        async fn execute(
            &self,
            _input: ToolInput,
            _ctx: ToolContext<'_>,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput {
                output: self.output.clone(),
                is_display: false,
                images: Vec::new(),
            })
        }
    }

    fn capped(caps: ToolCapabilities, output: String) -> CappedTool {
        CappedTool { caps, output }
    }

    fn medium_caps() -> ToolCapabilities {
        ToolCapabilities {
            max_result_size_chars: crate::tool::MaxResultSizeChars::Medium,
            ..ToolCapabilities::default()
        }
    }

    /// A tool's own tier is the cap — the executor no longer applies one size
    /// to every tool alike.
    #[tokio::test]
    async fn a_tool_that_declares_a_smaller_tier_is_cut_to_it() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let tool = capped(medium_caps(), "x".repeat(60_000));

        let out = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();

        assert_eq!(
            out.output.chars().count(),
            50_000 + "\n... [truncated]".len()
        );
        assert!(out.output.ends_with("\n... [truncated]"));
    }

    /// The default tier is the old flat cap, so the 45 tools that declare
    /// nothing are unchanged.
    #[tokio::test]
    async fn a_tool_that_declares_nothing_keeps_the_old_flat_cap() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let tool = capped(ToolCapabilities::default(), "x".repeat(1_048_577));

        let out = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();

        assert_eq!(
            out.output.chars().count(),
            1_048_576 + "\n... [truncated]".len()
        );
    }

    /// `1`/`0` in the reference means "no cap", and no cap means untouched.
    #[tokio::test]
    async fn an_unlimited_tool_is_not_truncated() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let tool = capped(
            ToolCapabilities {
                max_result_size_chars: crate::tool::MaxResultSizeChars::Unlimited,
                ..ToolCapabilities::default()
            },
            "x".repeat(2_000_000),
        );

        let out = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();

        assert_eq!(out.output.chars().count(), 2_000_000);
        assert!(!out.output.contains("truncated"));
    }

    /// The cap counts characters. A byte-index cut inside a multi-byte
    /// character panics; this output is three bytes per character, so a byte
    /// cap would land mid-character and a naive `String::truncate` would blow
    /// up here.
    #[tokio::test]
    async fn multibyte_output_is_cut_on_a_character_boundary() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let tool = capped(
            ToolCapabilities {
                max_result_size_chars: crate::tool::MaxResultSizeChars::Tiny,
                ..ToolCapabilities::default()
            },
            "漢".repeat(10_001),
        );

        let out = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();

        assert_eq!(
            out.output.chars().count(),
            10_000 + "\n... [truncated]".len()
        );
        assert!(out.output.starts_with("漢"));
    }

    /// The operator ceiling can lower a tool's declared tier, never raise it.
    #[tokio::test]
    async fn the_operator_ceiling_lowers_a_declared_tier() {
        let executor = ToolExecutor::new(ExecutionConfig {
            max_result_size_chars: 100,
            ..ExecutionConfig::default()
        });
        let tool = capped(medium_caps(), "x".repeat(1_000));

        let out = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();

        assert_eq!(out.output.chars().count(), 100 + "\n... [truncated]".len());
    }

    /// A tool that does not manage its own deadline is cut at the executor's.
    struct SlowTool {
        caps: ToolCapabilities,
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl Tool for SlowTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "slow".into(),
                tier: crate::tool::ToolTier::Baseline,
                input_schema: serde_json::json!({}),
                output_schema: serde_json::json!({}),
                requires_approval: false,
                is_enabled: true,
                is_read_only: false,
                is_concurrency_safe: true,
                interrupt_behavior: crate::tool::InterruptBehavior::RunToCompletion,
            }
        }

        fn capabilities(&self) -> ToolCapabilities {
            self.caps
        }

        async fn execute(
            &self,
            _input: ToolInput,
            _ctx: ToolContext<'_>,
        ) -> Result<ToolOutput, ToolError> {
            tokio::time::sleep(self.delay).await;
            Ok(ToolOutput {
                output: "finished".into(),
                is_display: false,
                images: Vec::new(),
            })
        }
    }

    fn short_timeout_config() -> ExecutionConfig {
        ExecutionConfig {
            default_timeout: Duration::from_millis(50),
            ..ExecutionConfig::default()
        }
    }

    #[tokio::test]
    async fn a_tool_without_its_own_deadline_is_cut_at_the_executor_default() {
        let executor = ToolExecutor::new(short_timeout_config());
        let tool = SlowTool {
            caps: ToolCapabilities::default(),
            delay: Duration::from_millis(500),
        };
        assert!(matches!(
            executor
                .execute_single(&tool, test_input(""), test_ctx())
                .await,
            Err(ToolError::Timeout { .. })
        ));
    }

    /// The shell tools enforce the call's own `timeout` (up to ten minutes), so
    /// the executor's much smaller default must not cut them off first.
    #[tokio::test]
    async fn a_tool_with_its_own_deadline_is_not_cut_by_the_executor_default() {
        let executor = ToolExecutor::new(short_timeout_config());
        let tool = SlowTool {
            caps: ToolCapabilities {
                self_managed_timeout: true,
                ..ToolCapabilities::default()
            },
            delay: Duration::from_millis(150),
        };

        let out = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();
        assert_eq!(out.output, "finished");
    }

    /// A read-only tool whose answer advances with every call — the shape of a
    /// job poll.
    struct PollTool {
        caps: ToolCapabilities,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tool for PollTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "poll".into(),
                tier: crate::tool::ToolTier::Baseline,
                input_schema: serde_json::json!({}),
                output_schema: serde_json::json!({}),
                requires_approval: false,
                is_enabled: true,
                is_read_only: true,
                is_concurrency_safe: true,
                interrupt_behavior: crate::tool::InterruptBehavior::RunToCompletion,
            }
        }

        fn capabilities(&self) -> ToolCapabilities {
            self.caps
        }

        async fn execute(
            &self,
            _input: ToolInput,
            _ctx: ToolContext<'_>,
        ) -> Result<ToolOutput, ToolError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(ToolOutput {
                output: format!("poll {n}"),
                is_display: false,
                images: Vec::new(),
            })
        }
    }

    /// The cache is what makes a repeated read cheap, so a read-only tool is
    /// cached by default.
    #[tokio::test]
    async fn a_read_only_tool_is_served_from_cache_on_a_repeat_call() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let tool = PollTool {
            caps: ToolCapabilities::default(),
            calls: Arc::new(AtomicUsize::new(0)),
        };

        let first = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();
        let second = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();

        assert_eq!(
            (first.output.as_str(), second.output.as_str()),
            ("poll 1", "poll 1")
        );
        assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
    }

    /// A tool that reports on something still moving opts out: polling with
    /// unchanged arguments must reach the tool, not a five-minute-old answer.
    #[tokio::test]
    async fn a_tool_that_skips_the_cache_is_called_every_time() {
        let executor = ToolExecutor::new(ExecutionConfig::default());
        let tool = PollTool {
            caps: ToolCapabilities {
                skip_result_cache: true,
                ..ToolCapabilities::default()
            },
            calls: Arc::new(AtomicUsize::new(0)),
        };

        let first = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();
        let second = executor
            .execute_single(&tool, test_input(""), test_ctx())
            .await
            .unwrap();

        assert_eq!(
            (first.output.as_str(), second.output.as_str()),
            ("poll 1", "poll 2")
        );
        assert_eq!(tool.calls.load(Ordering::SeqCst), 2);
    }
}
