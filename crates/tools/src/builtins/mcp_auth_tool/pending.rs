//! The hand-off a pending flow is parked in, so a flow that was
//! started in one run can be finished in the next.
//!
//! Split out of the mcp_auth_tool monolith.

use super::{PENDING_FILE, Path, PathBuf, ToolOutput};

/// Persist a pending hand-off and describe any failure in the note the caller
/// sees, because a hand-off that was not written is not finishable later.
#[allow(clippy::too_many_arguments)]
pub(super) fn pending_note(
    path: &Path,
    server_url: &str,
    state: &str,
    code_verifier: &str,
    authorization_endpoint: &str,
    token_endpoint: &str,
    reason: &str,
) -> String {
    match save_pending(
        path,
        PendingFlow {
            server_url: server_url.to_string(),
            state: state.to_string(),
            code_verifier: code_verifier.to_string(),
            authorization_endpoint: Some(authorization_endpoint.to_string()),
            token_endpoint: Some(token_endpoint.to_string()),
        },
    ) {
        Ok(()) => reason.to_string(),
        Err(error) => format!(
            "{reason} The pending hand-off could not be saved ({error}), so a later call \
             will need both `code` and `code_verifier`."
        ),
    }
}

/// The response for a flow that has to be finished by hand.
///
/// `state` is included because a pasted redirect URL is checked against it;
/// the verifier is included because the finishing call may be a different
/// invocation from the one that started the flow.
pub(super) fn pending_output(auth_url: &str, note: &str) -> ToolOutput {
    // The PKCE verifier and state are NOT echoed to the model: they are the
    // flow's secrets, and everything the model needs to say — the redirect
    // URL, or a pasted `code` — is enough to resume, because the pending flow
    // on disk holds the verifier. A model-controlled prompt could exfiltrate
    // what it is shown.
    ToolOutput {
        output: serde_json::json!({
            "authenticated": false,
            "auth_url": auth_url,
            "note": format!(
                "{note} Open auth_url in a browser, then call McpAuth again with the full \
                 redirect_url — the pending flow is resumed from disk."
            ),
        })
        .to_string(),
        is_display: true,
        images: Vec::new(),
    }
}

/// One hand-off flow waiting to be finished by a later call.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct PendingFlow {
    pub(super) server_url: String,
    pub(super) state: String,
    pub(super) code_verifier: String,
    #[serde(default)]
    pub(super) authorization_endpoint: Option<String>,
    #[serde(default)]
    pub(super) token_endpoint: Option<String>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct PendingStore {
    #[serde(default)]
    pub(super) flows: Vec<PendingFlow>,
}

/// The pending-flow file that sits beside the token store.
pub(super) fn pending_path(token_path: &Path) -> PathBuf {
    token_path.with_file_name(PENDING_FILE)
}

/// The pending flow for `server_url`, if one was written.
pub(super) fn load_pending(path: &Path, server_url: &str) -> Option<PendingFlow> {
    let content = std::fs::read_to_string(path).ok()?;
    let store: PendingStore = serde_json::from_str(&content).ok()?;
    store
        .flows
        .into_iter()
        .find(|flow| flow.server_url == server_url)
}

pub(super) fn save_pending(path: &Path, flow: PendingFlow) -> Result<(), String> {
    // Pending hand-offs are ephemeral: a corrupt file is replaced rather than
    // blocking sign-in. The token store is the durable one and is never
    // overwritten this way.
    let mut store = std::fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str::<PendingStore>(&content).ok())
        .unwrap_or_default();
    store
        .flows
        .retain(|entry| entry.server_url != flow.server_url);
    store.flows.push(flow);

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    }
    let content = serde_json::to_string_pretty(&store).map_err(|e| format!("serialize: {e}"))?;
    std::fs::write(path, content).map_err(|e| format!("write: {e}"))
}

pub(super) fn remove_pending(path: &Path, server_url: &str) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(mut store) = serde_json::from_str::<PendingStore>(&content) else {
        return;
    };
    store.flows.retain(|flow| flow.server_url != server_url);
    if let Ok(content) = serde_json::to_string_pretty(&store) {
        let _ = std::fs::write(path, content);
    }
}

/// Parse `code` and `state` out of a pasted redirect URL.
///
/// The URL comes from the user's address bar, so it is untrusted input: the
/// query is percent-decoded by `Url`, and an `error` parameter is reported
/// rather than mistaken for a missing code.
pub(super) fn parse_redirect_url(value: &str) -> Result<(String, Option<String>), String> {
    let url = url::Url::parse(value).map_err(|error| format!("not a URL: {error}"))?;

    let mut code = None;
    let mut state = None;
    let mut error = None;
    for (name, value) in url.query_pairs() {
        match name.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error" => error = Some(value.into_owned()),
            _ => {}
        }
    }

    if let Some(error) = error {
        return Err(format!("authorization was not granted: {error}"));
    }
    let code = code.ok_or_else(|| "no `code` parameter".to_string())?;
    Ok((code, state))
}
