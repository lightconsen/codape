//! Transport frame construction: permission request frames, the parsed
//! permission response, generic reply/error envelopes, and the session
//! state walk that finishes a session through the permitted transitions.

use super::PERMISSION_REQUEST_TYPE;
use crate::permission::{PendingPermission, PermissionResponse};
use serde::Deserialize;

use crate::state::{BridgeSessionState, BridgeSessionStateMachine};
use crate::transport::TransportMessage;

/// Walk a session to `Running` through the transitions the machine permits.
///
/// Sessions normally arrive here already running (the launcher marks them
/// when it starts the child); this also covers a session completed without
/// that call and a session that was waiting for permission when it finished.
pub(super) fn drive_to_running(
    machine: &mut BridgeSessionStateMachine,
    worktree_created: bool,
) -> Result<(), String> {
    if machine.is_terminal() {
        return Err(format!(
            "cannot drive terminal session '{}' to running",
            machine.session_id
        ));
    }

    while !matches!(machine.current, BridgeSessionState::Running) {
        let next = match &machine.current {
            BridgeSessionState::Assigned => BridgeSessionState::Preparing,
            BridgeSessionState::Preparing if worktree_created => {
                BridgeSessionState::CreatingWorktree
            }
            BridgeSessionState::Preparing | BridgeSessionState::CreatingWorktree => {
                BridgeSessionState::Spawning
            }
            BridgeSessionState::Spawning | BridgeSessionState::AwaitingPermission => {
                BridgeSessionState::Running
            }
            BridgeSessionState::Running => break,
            other => {
                return Err(format!("cannot reach running from session state '{other}'"));
            }
        };
        machine
            .transition(next)
            .map_err(|e| format!("state transition failed: {e}"))?;
    }
    Ok(())
}

/// Build the frame that asks the gateway to show a pending permission.
pub(super) fn permission_request_frame(request: &PendingPermission) -> TransportMessage {
    permission_request_frame_with_id(&request.id, request)
}

/// Build the frame under an explicit wire id.
pub(super) fn permission_request_frame_with_id(
    request_id: &str,
    request: &PendingPermission,
) -> TransportMessage {
    TransportMessage {
        r#type: PERMISSION_REQUEST_TYPE.to_string(),
        correlation_id: Some(request_id.to_string()),
        payload: serde_json::json!({
            "request_id": request_id,
            "session_id": request.session_id,
            "tool": request.tool,
            "args": request.args,
        })
        .to_string(),
        metadata: std::collections::HashMap::new(),
    }
}

/// A `permission_response` frame.
///
/// Two spellings are accepted so a gateway can answer with the router's own
/// `PermissionResponse` shape (`{"response": {...}}`) or the simpler
/// `{"allowed": true, "always": false}`. `allowed` wins when both are present.
#[derive(Debug, Deserialize)]
pub(super) struct PermissionResponseFrame {
    request_id: String,
    #[serde(default)]
    allowed: Option<bool>,
    #[serde(default)]
    always: bool,
    #[serde(default)]
    response: Option<PermissionResponse>,
}

impl PermissionResponseFrame {
    /// The request this answers and the decision to feed the router.
    pub(super) fn into_response(self) -> (String, PermissionResponse) {
        let response = match (self.allowed, self.response) {
            (Some(allowed), _) => {
                if allowed {
                    PermissionResponse::Allow {
                        always: self.always,
                    }
                } else {
                    PermissionResponse::Deny
                }
            }
            (None, Some(response)) => response,
            // An answer that says neither allow nor deny is a denial: silence
            // must not become consent.
            (None, None) => PermissionResponse::Deny,
        };
        (self.request_id, response)
    }
}

/// Build the frame that answers `request`.
pub(super) fn transport_reply(
    request: &TransportMessage,
    r#type: &str,
    payload: String,
) -> TransportMessage {
    TransportMessage {
        r#type: r#type.to_string(),
        correlation_id: request.correlation_id.clone(),
        payload,
        metadata: std::collections::HashMap::new(),
    }
}

/// Build the frame that reports a message the worker could not read.
pub(super) fn transport_error(request: &TransportMessage, reason: &str) -> TransportMessage {
    transport_reply(
        request,
        "error",
        serde_json::json!({ "error": reason }).to_string(),
    )
}
