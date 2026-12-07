//! The items a turn leaves pending for the next one: tool calls waiting
//! on a result, permissions and elevations waiting on an answer, and the
//! deliverable paths a run owes.
//!
//! Split out of the engine monolith (§6.5).

use super::{Path, PathBuf, PermissionResponse, ToolCall};

/// An assembled tool call ready for execution.
#[derive(Debug, Clone)]
pub struct PendingToolCall {
    /// Unique tool call ID.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// JSON input arguments.
    pub input: serde_json::Value,
}

impl From<&ToolCall> for PendingToolCall {
    fn from(tc: &ToolCall) -> Self {
        Self {
            id: tc.id.clone(),
            name: tc.name.clone(),
            input: tc.input.clone(),
        }
    }
}

/// A resolved permission response.
#[derive(Debug, Clone)]
pub struct ResolvedPermission {
    /// The tool call ID this permission is for.
    pub tool_call_id: String,
    /// Whether the user approved.
    pub response: PermissionResponse,
}

/// A pending elevation request awaiting user response.
#[derive(Debug, Clone)]
pub struct PendingElevation {
    /// The tool call ID that needs elevation.
    pub tool_call_id: String,
    /// Tool name.
    pub tool_name: String,
    /// JSON input arguments.
    pub input: serde_json::Value,
    /// Request ID for the event.
    pub request_id: String,
    /// Why this call needs an explicit elevation decision.
    pub reason: String,
}

/// A resolved elicitation response.
#[derive(Debug, Clone)]
pub struct ResolvedElicitation {
    /// The elicitation request ID.
    pub request_id: String,
    /// User's response (if approved).
    pub response: Option<String>,
}

/// One required path that is not yet a deliverable: missing, an empty file,
/// or an empty directory (the deliverable is a file inside it).
fn artifact_missing(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {
            std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
        }
        Ok(meta) => meta.len() == 0,
        Err(_) => true,
    }
}

/// Watches the deliverable paths a run owes against its turn budget.
///
/// A model that never hears the budget cannot pace itself, and a headless run
/// has nobody to notice that the measurements are done and the file is not
/// written. The reminder fires between turns at the 50 % and 90 % marks while
/// any required path is still missing, and goes quiet once every path exists.
pub(super) struct ArtifactWatch {
    /// The deliverables the run must leave on disk.
    pub(super) paths: Vec<PathBuf>,
    /// Milestones already told to the model: 50 % and 90 % of the turn budget.
    pub(super) announced: [bool; 2],
}

impl ArtifactWatch {
    /// The reminder due at this turn boundary, if any.
    ///
    /// Fires once per milestone and only while a required path is missing — a
    /// deliverable already on disk does not need guarding. The path check is
    /// the CLI's own rule, so the reminder and the end-of-run guard agree on
    /// what "missing" means.
    pub(super) fn reminder(&mut self, turn_number: u32, max_turns: u32) -> Option<String> {
        const MILESTONES: [u32; 2] = [50, 90];
        if max_turns == 0 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        let used_percent = (u64::from(turn_number) * 100 / u64::from(max_turns)) as u32;
        let due = MILESTONES
            .iter()
            .enumerate()
            .find(|(index, milestone)| used_percent >= **milestone && !self.announced[*index])
            .map(|(index, _)| index)?;
        let missing: Vec<String> = self
            .paths
            .iter()
            .filter(|path| artifact_missing(path))
            .map(|path| path.display().to_string())
            .collect();
        if missing.is_empty() {
            return None;
        }
        self.announced[due] = true;
        Some(format!(
            "Budget check ({used_percent}% of the turn budget used): the required deliverable \
             is still missing: {}. Write the best version you have now, then keep improving \
             it — do not keep measuring instead of delivering.",
            missing.join("; ")
        ))
    }
}
