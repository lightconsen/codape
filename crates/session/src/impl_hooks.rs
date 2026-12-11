//! Firing hooks: the lifecycle points a command path queues and the loop
//! drains, and the two release/upgrade paths that read them.
//!
//! Sixth slice of the `impl ReplLoop` split.

use crate::host_structs::SessionHost;
use std::sync::Arc;

impl SessionHost {
    /// Fire a lifecycle hook that a synchronous command path queued.
    ///
    /// The pending value is taken before the await, so a hook that fails is
    /// not replayed on a later turn and a successful one fires exactly once.
    pub async fn drain_pending_setup_hook(&mut self) {
        let Some(command) = self.pending_setup.take() else {
            return;
        };
        let Some(ref engine) = self.session.engine else {
            return;
        };
        let mut context = std::collections::HashMap::new();
        context.insert("command".to_string(), command.clone());
        let result = engine
            .fire_lifecycle_hook(codape_hooks::HookEvent::Setup.as_str(), &command, &context)
            .await;
        if !result.errors.is_empty() {
            tracing::warn!(errors = ?result.errors, "Setup hook errors");
        }
    }

    /// Fire one lifecycle event at the hooks this session installed.
    ///
    /// This is what `/hooks test <event>` asks for. It uses the executor the
    /// session built at startup, so the answer is about the hooks that are
    /// actually installed — the only version of the question that means
    /// anything, since rewriting the file would not reach them.
    ///
    /// It cannot say how many hooks matched: `HookFireResult` reports
    /// outcomes, not counts, and an event with no hook and an event whose hook
    /// said nothing both come back empty.
    pub async fn fire_test_hook(&self, event: &str) -> String {
        let Some(ref engine) = self.session.engine else {
            return format!("No session engine, so the '{event}' hook cannot be fired.");
        };
        Self::fire_hook_for_test(
            engine.hook_executor(),
            event,
            &engine.session().session_id.to_string(),
        )
        .await
    }

    /// The body of `/hooks test`, taking the executor rather than the engine.
    ///
    /// Split out so the TUI path can move the `Arc` into a spawned task — the
    /// engine itself cannot be moved, but the executor it exposes can.
    pub async fn fire_hook_for_test(
        executor: Arc<dyn codape_core::hook_executor::HookExecutor + Send + Sync>,
        event: &str,
        session_id: &str,
    ) -> String {
        let mut context = std::collections::HashMap::new();
        context.insert("hook_event_name".to_string(), event.to_string());
        context.insert("session_id".to_string(), session_id.to_string());
        let result = executor.fire_hook(event, "/hooks test", &context).await;

        if result.failed {
            let detail = if result.errors.is_empty() {
                "it could not be run or its output could not be parsed".to_string()
            } else {
                result.errors.join("; ")
            };
            format!("'{event}' failed: {detail}")
        } else if result.errors.is_empty() {
            format!(
                "'{event}' fired cleanly. No hook answered it, or the ones that ran had \
                 nothing to say."
            )
        } else {
            format!("'{event}' fired with errors: {}", result.errors.join("; "))
        }
    }
}
