use super::*;

/// The pending flow on disk for `server_url` — the source of the state
/// and verifier a resumed call needs, since the output no longer echoes
/// them to the model.
fn pending_flow(path: &Path, server_url: &str) -> serde_json::Value {
    let content = std::fs::read_to_string(path).expect("pending file exists");
    let store: serde_json::Value = serde_json::from_str(&content).unwrap();
    store["flows"]
        .as_array()
        .and_then(|flows| {
            flows
                .iter()
                .find(|flow| flow["server_url"] == serde_json::json!(server_url))
                .cloned()
        })
        .expect("a pending flow for the server")
}

use super::discovery::{discovery_candidates, issuer_matches, normalize_issuer};
use super::pending::{load_pending, pending_path};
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
async fn mcp_auth_returns_auth_url() {
    let dir = tempfile::tempdir().unwrap();
    let output = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            // Nothing listens here, so discovery fails fast and the
            // conventional endpoint is used.
            arguments: serde_json::json!({ "server_url": "http://127.0.0.1:1" }),
        },
        &dir.path().join("mcp_tokens.json"),
    )
    .await
    .unwrap();
    assert!(output.output.contains("auth_url"));
}

#[tokio::test]
async fn mcp_auth_missing_url() {
    let result = McpAuthTool
        .execute(
            ToolInput {
                call_id: "1".into(),
                name: "McpAuth".into(),
                arguments: serde_json::json!({}),
            },
            test_ctx(),
        )
        .await;
    assert!(result.is_err());
}

#[test]
fn code_challenge_matches_the_rfc_7636_example() {
    // RFC 7636 appendix B.
    assert_eq!(
        code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

#[test]
fn offline_access_is_only_added_to_the_default_scope() {
    let advertised = vec!["mcp".to_string(), "offline_access".to_string()];
    assert_eq!(
        scope_with_offline_access("mcp", &advertised),
        "mcp offline_access"
    );
    // A server that does not advertise it must not be asked for it.
    let without = vec!["mcp".to_string()];
    assert_eq!(scope_with_offline_access("mcp", &without), "mcp");
    // Asking twice would not change the request.
    assert_eq!(
        scope_with_offline_access("mcp offline_access", &advertised),
        "mcp offline_access"
    );
}

/// The default scope asks for `offline_access` when the server advertises
/// it: many OIDC servers issue no refresh token without it.
#[tokio::test]
async fn the_default_scope_requests_offline_access_when_advertised() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata = format!(
        r#"{{"issuer":"{base}","authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token","scopes_supported":["mcp","offline_access"],"code_challenge_methods_supported":["S256"]}}"#
    );
    let handle = std::thread::spawn(move || {
        // Discovery makes two GETs — resource metadata, then issuer
        // metadata — and both are answered with the same document.
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            write_response(&mut stream, "200 OK", &metadata);
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");
    let output = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": base, "headless": true }),
        },
        &path,
    )
    .await
    .unwrap();
    handle.join().unwrap();

    let parsed: serde_json::Value = serde_json::from_str(&output.output).unwrap();
    let auth_url = url::Url::parse(parsed["auth_url"].as_str().unwrap()).unwrap();
    let scope = auth_url
        .query_pairs()
        .find(|(key, _)| key == "scope")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    assert!(
        scope
            .split_whitespace()
            .any(|item| item == "offline_access"),
        "the default scope did not ask for offline_access: {scope:?}"
    );
    assert!(
        scope.split_whitespace().any(|item| item == "mcp"),
        "the mcp scope was dropped: {scope:?}"
    );
}

#[test]
fn code_verifier_is_unreserved_and_long_enough() {
    let verifier = code_verifier();
    assert!(
        (43..=128).contains(&verifier.len()),
        "verifier length {} is outside the RFC 7636 range",
        verifier.len()
    );
    assert!(
        verifier
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~')),
        "verifier has characters RFC 7636 does not allow: {verifier}"
    );
    assert_ne!(verifier, code_verifier(), "verifiers must not repeat");
}

/// The pending (manual) response has to carry everything a second call
/// needs, or the instruction it prints is not followable.
/// The headless path must return immediately with everything a later call
/// needs, and must persist the pending flow for a different invocation.
#[tokio::test]
async fn an_unusable_browser_returns_a_finishable_flow() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");
    let started = std::time::Instant::now();
    let output = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": "http://127.0.0.1:1" }),
        },
        &path,
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    let parsed: serde_json::Value = serde_json::from_str(&output.output).unwrap();

    assert_eq!(parsed["authenticated"], false);
    assert!(
        parsed["auth_url"]
            .as_str()
            .unwrap()
            .contains("code_challenge_method=S256"),
        "the authorize URL does not ask for PKCE: {}",
        parsed["auth_url"]
    );
    // The secrets are NOT echoed to the model (a prompt could exfiltrate
    // them); the pending file holds them and the resume path reads it.
    assert!(
        parsed.get("code_verifier").is_none(),
        "the output must not carry the verifier: {parsed}"
    );
    assert!(
        parsed.get("state").is_none(),
        "the output must not carry the state: {parsed}"
    );
    let pending_file = pending_path(&path);
    let stored = pending_flow(&pending_file, "http://127.0.0.1:1");
    assert!(
        stored["code_verifier"]
            .as_str()
            .is_some_and(|v| v.len() >= 43),
        "no verifier on disk to finish the flow with: {stored}"
    );
    assert!(
        stored["state"]
            .as_str()
            .is_some_and(|v| v.starts_with("codape-")),
        "no state on disk to verify a pasted redirect with: {stored}"
    );

    // No browser means no callback: the call must not sit on the timeout.
    assert!(
        elapsed < Duration::from_secs(2),
        "the headless path blocked for {elapsed:?}"
    );

    // The hand-off has to be readable by the next process: the store
    // keeps one flow with both secrets, which is what the resume path
    // loads when the model comes back with the redirect URL.
    let pending_file = pending_path(&path);
    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pending_file).unwrap()).unwrap();
    assert_eq!(
        store["flows"].as_array().map(Vec::len),
        Some(1),
        "one pending flow: {store}"
    );
    assert!(
        store["flows"][0]["state"]
            .as_str()
            .is_some_and(|v| v.starts_with("codape-")),
        "{store}"
    );
}

/// A headless call with `wait_for_callback` binds the loopback port, saves
/// the pending flow, and finishes the sign-in when the browser's callback
/// arrives — the SSH-tunnel case, driven locally.
#[tokio::test]
async fn a_headless_waiting_callback_finishes_the_flow() {
    use std::io::Write as _;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata = format!(
        r#"{{"issuer":"{base}","authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token","token_endpoint_auth_methods_supported":["none"],"code_challenge_methods_supported":["S256"]}}"#
    );
    let handle = std::thread::spawn(move || {
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST ") {
                write_response(
                    &mut stream,
                    "200 OK",
                    r#"{"access_token":"cb-token","refresh_token":"cb-refresh","expires_in":3600}"#,
                );
                return request;
            }
            write_response(&mut stream, "200 OK", &metadata);
        }
    });

    // A port nothing else is using, passed in so the redirect URI and the
    // listener cannot disagree.
    let port = {
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");
    let pending = pending_path(&path);
    let task_path = path.clone();
    let task = tokio::spawn(async move {
        authenticate(
            ToolInput {
                call_id: "1".into(),
                name: "McpAuth".into(),
                arguments: serde_json::json!({
                    "server_url": base,
                    "headless": true,
                    "wait_for_callback": true,
                    "callback_port": port,
                }),
            },
            &task_path,
        )
        .await
    });

    // The listener is bound before the pending flow is written, so once
    // the flow exists the callback can be delivered.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !pending.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the pending flow never appeared"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let flows: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pending).unwrap()).unwrap();
    let state = flows["flows"][0]["state"].as_str().unwrap().to_string();

    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        client,
        "GET /callback?code=the_code&state={state} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    client.flush().unwrap();

    let output = task.await.unwrap().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&output.output).unwrap();
    assert_eq!(parsed["authenticated"], true, "{parsed}");

    let exchange = handle.join().unwrap();
    assert!(exchange.starts_with("POST /token "), "{exchange}");
    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(store["states"][0]["access_token"], "cb-token");
}

/// RFC 8628: a headless session whose server advertises a device endpoint
/// gets a user code immediately, and a background poll persists the token
/// once the code is approved. PKCE is not part of this flow.
#[tokio::test]
async fn a_headless_device_flow_polls_and_persists_the_token() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata = format!(
        r#"{{"issuer":"{base}","authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token","device_authorization_endpoint":"{base}/device","token_endpoint_auth_methods_supported":["none"]}}"#
    );
    let device = r#"{"device_code":"dev-code","user_code":"ABCD-EFGH","verification_uri":"https://example.test/device","expires_in":30,"interval":1}"#;
    let handle = std::thread::spawn(move || {
        let mut token_polls = 0;
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST /device ") {
                write_response(&mut stream, "200 OK", device);
            } else if request.starts_with("POST /token ") {
                token_polls += 1;
                if token_polls == 1 {
                    write_response(
                        &mut stream,
                        "400 Bad Request",
                        r#"{"error":"authorization_pending"}"#,
                    );
                } else {
                    write_response(
                        &mut stream,
                        "200 OK",
                        r#"{"access_token":"device-tok","refresh_token":"device-ref","expires_in":3600}"#,
                    );
                    return token_polls;
                }
            } else {
                write_response(&mut stream, "200 OK", &metadata);
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");
    let started = std::time::Instant::now();
    let output = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": base, "headless": true }),
        },
        &path,
    )
    .await
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the device hand-off must return without waiting for approval"
    );

    let parsed: serde_json::Value = serde_json::from_str(&output.output).unwrap();
    assert_eq!(parsed["device_flow"], true, "{parsed}");
    assert_eq!(parsed["user_code"], "ABCD-EFGH", "{parsed}");
    assert!(
        parsed["note"]
            .as_str()
            .unwrap_or_default()
            .contains("ABCD-EFGH"),
        "the note must show the code: {parsed}"
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let stored = std::fs::read_to_string(&path).unwrap_or_default();
        if stored.contains("device-tok") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the background poll did not persist the token: {stored}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        handle.join().unwrap(),
        2,
        "the first poll should have been retried after authorization_pending"
    );

    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(store["states"][0]["access_token"], "device-tok");
    assert_eq!(store["states"][0]["refresh_token"], "device-ref");
    assert_eq!(
        store["states"][0]["device_authorization_endpoint"],
        format!("{base}/device"),
        "the device endpoint must be persisted for a later sign-in"
    );
}

/// A pasted full redirect URL is parsed, its state checked against the
/// pending flow, and its code exchanged with the original verifier.
#[tokio::test]
async fn a_pasted_redirect_url_finishes_the_pending_flow() {
    let (endpoint, server) =
        spawn_token_endpoint(r#"{"access_token":"tok","refresh_token":"ref","expires_in":3600}"#);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");

    // First call: no browser in tests, so this is the headless hand-off.
    let _pending_output = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": endpoint }),
        },
        &path,
    )
    .await
    .unwrap();
    // The flow's secrets live on disk now, not in the echoed output.
    let flow = pending_flow(&pending_path(&path), &endpoint);
    let state = flow["state"].as_str().unwrap();
    let verifier = flow["code_verifier"].as_str().unwrap();

    // Second call: paste what the browser landed on.
    let redirect_url = format!("http://localhost:8765/callback?code=the_code&state={state}");
    let output = authenticate(
        ToolInput {
            call_id: "2".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": endpoint,
                "redirect_url": redirect_url,
            }),
        },
        &path,
    )
    .await
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&output.output).unwrap();
    assert_eq!(parsed["authenticated"], true, "{parsed}");
    assert_eq!(parsed["persisted"], true);

    let request = server.join().unwrap();
    assert!(request.contains("code=the_code"), "{request}");
    assert!(
        request.contains(&format!("code_verifier={verifier}")),
        "the original verifier was not used: {request}"
    );

    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(store["states"][0]["access_token"], "tok");

    // The finished flow is no longer pending.
    assert!(load_pending(&pending_path(&path), &endpoint).is_none());
}

/// The helpers here mirror `codape_mcp::oauth`; this pins the shapes the
/// two crates have to agree on.
#[test]
fn discovery_helpers_mirror_the_mcp_crate() {
    assert_eq!(
        normalize_issuer("https://id.example/realms/demo/?a=1#f").as_deref(),
        Some("https://id.example/realms/demo")
    );
    assert_eq!(
        discovery_candidates("https://id.example/realms/demo").unwrap(),
        vec![
            "https://id.example/.well-known/oauth-authorization-server/realms/demo",
            "https://id.example/.well-known/oauth-authorization-server",
            "https://id.example/realms/demo/.well-known/openid-configuration",
            "https://id.example/.well-known/openid-configuration",
        ]
    );
    assert!(discovery_candidates("http://id.example/realms/demo").is_none());

    let matching = serde_json::json!({ "issuer": "https://id.example/realms/demo/" });
    assert!(issuer_matches(&matching, "https://id.example/realms/demo"));
    let mismatched = serde_json::json!({ "issuer": "https://id.example/other" });
    assert!(!issuer_matches(
        &mismatched,
        "https://id.example/realms/demo"
    ));
}

/// A Keycloak-style issuer mounted under a path is discovered via RFC 8414
/// path insertion, and the result is cached so a second invocation does
/// not probe the metadata again.
#[tokio::test]
async fn a_path_mounted_issuer_is_discovered_and_cached() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let issuer = format!("{base}/realms/demo");
    let metadata = format!(
        r#"{{"issuer":"{issuer}","authorization_endpoint":"{issuer}/protocol/openid-connect/auth","token_endpoint":"{issuer}/protocol/openid-connect/token","scopes_supported":["openid","mcp"]}}"#
    );
    let handle = std::thread::spawn(move || {
        let mut probes = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST ") {
                write_response(
                    &mut stream,
                    "200 OK",
                    r#"{"access_token":"tok","refresh_token":"ref","expires_in":3600}"#,
                );
                return (probes, request);
            }
            probes.push(request);
            write_response(&mut stream, "200 OK", &metadata);
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");

    let pending = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": issuer }),
        },
        &path,
    )
    .await
    .unwrap();
    let pending: serde_json::Value = serde_json::from_str(&pending.output).unwrap();
    assert!(
        pending["auth_url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{issuer}/protocol/openid-connect/auth?")),
        "the discovered authorize endpoint was not used: {}",
        pending["auth_url"]
    );

    let flow = pending_flow(&pending_path(&path), &issuer);
    let output = authenticate(
        ToolInput {
            call_id: "2".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": issuer,
                "code": "the_code",
                "code_verifier": flow["code_verifier"],
            }),
        },
        &path,
    )
    .await
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&output.output).unwrap();
    assert_eq!(parsed["authenticated"], true, "{parsed}");

    let (probes, exchange) = handle.join().unwrap();
    assert_eq!(
        probes.len(),
        2,
        "the fresh metadata cache was ignored: {probes:?}"
    );
    assert!(
        probes[0].starts_with("GET /.well-known/oauth-protected-resource/realms/demo "),
        "the protected-resource probe did not come first: {}",
        probes[0]
    );
    assert!(
        probes[1].starts_with("GET /.well-known/oauth-authorization-server/realms/demo "),
        "path insertion was not tried first: {}",
        probes[1]
    );
    assert!(
        exchange.starts_with("POST /realms/demo/protocol/openid-connect/token "),
        "the discovered token endpoint was not used: {exchange}"
    );

    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        store["states"][0]["token_endpoint"],
        format!("{issuer}/protocol/openid-connect/token")
    );
    assert_eq!(
        store["states"][0]["scopes_supported"],
        serde_json::json!(["openid", "mcp"])
    );
    assert!(
        store["states"][0]["discovery_expires_at"]
            .as_i64()
            .is_some_and(|at| at > chrono::Utc::now().timestamp()),
        "the discovery cache has no future expiry: {store}"
    );
}

/// Discovery's advertised endpoints are the ones actually used: the
/// authorize URL comes from the metadata, and the exchange goes to the
/// advertised token endpoint rather than `/oauth/token`.
#[tokio::test]
async fn discovered_endpoints_drive_the_authorization_and_token_urls() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata = format!(
        r#"{{"authorization_endpoint":"{base}/custom/authorize","token_endpoint":"{base}/custom/token"}}"#
    );
    let handle = std::thread::spawn(move || {
        let mut probes = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST ") {
                write_response(
                    &mut stream,
                    "200 OK",
                    r#"{"access_token":"tok","expires_in":3600}"#,
                );
                return (probes, request);
            }
            probes.push(request);
            write_response(&mut stream, "200 OK", &metadata);
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");

    // First call has no code: it returns the pending hand-off, whose
    // authorize URL must come from discovery.
    let pending = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": base }),
        },
        &path,
    )
    .await
    .unwrap();
    let pending: serde_json::Value = serde_json::from_str(&pending.output).unwrap();
    assert!(
        pending["auth_url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{base}/custom/authorize?")),
        "the conventional authorize path was used: {}",
        pending["auth_url"]
    );

    // Second call finishes the flow with a code.
    let flow = pending_flow(&pending_path(&path), &base);
    let output = authenticate(
        ToolInput {
            call_id: "2".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": base,
                "code": "the_code",
                "code_verifier": flow["code_verifier"],
            }),
        },
        &path,
    )
    .await
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&output.output).unwrap();
    assert_eq!(parsed["authenticated"], true, "{parsed}");

    let (probes, exchange) = handle.join().unwrap();
    assert!(
        probes
            .iter()
            .any(|probe| probe.starts_with("GET /.well-known/oauth-authorization-server ")),
        "{probes:?}"
    );
    assert!(
        probes
            .iter()
            .all(|probe| probe.starts_with("GET /.well-known/oauth-")),
        "only metadata should be probed: {probes:?}"
    );
    assert!(
        exchange.starts_with("POST /custom/token "),
        "the conventional token path was used: {exchange}"
    );

    // The discovered endpoints are persisted for the refresh path.
    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        store["states"][0]["token_endpoint"],
        format!("{base}/custom/token")
    );
}

/// RFC 9728: the resource metadata can name an authorization server on a
/// different origin. Discovery follows it, the authorization request and
/// the code exchange carry the RFC 8707 resource indicator, and the public
/// client (no secret) uses PKCE alone.
#[tokio::test]
async fn protected_resource_on_another_origin_drives_discovery() {
    use std::net::TcpListener;

    let as_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let as_base = format!("http://{}", as_listener.local_addr().unwrap());
    let resource_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let resource_base = format!("http://{}", resource_listener.local_addr().unwrap());
    let resource_url = format!("{resource_base}/mcp");

    let metadata = format!(
        r#"{{"issuer":"{as_base}","authorization_endpoint":"{as_base}/authorize","token_endpoint":"{as_base}/token","token_endpoint_auth_methods_supported":["none"],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"]}}"#
    );
    let resource_document = format!(
        r#"{{"resource":"{resource_url}","authorization_servers":["{as_base}"],"scopes_supported":["read"]}}"#
    );

    let as_handle = std::thread::spawn(move || {
        let mut metadata_requests = Vec::new();
        loop {
            let (mut stream, _) = as_listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST ") {
                write_response(
                    &mut stream,
                    "200 OK",
                    r#"{"access_token":"tok","refresh_token":"ref","expires_in":3600}"#,
                );
                return (metadata_requests, request);
            }
            metadata_requests.push(request);
            write_response(&mut stream, "200 OK", &metadata);
        }
    });
    let resource_handle = std::thread::spawn(move || {
        let (mut stream, _) = resource_listener.accept().unwrap();
        let request = read_request(&mut stream);
        write_response(&mut stream, "200 OK", &resource_document);
        request
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");

    let pending = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": resource_url }),
        },
        &path,
    )
    .await
    .unwrap();
    let pending: serde_json::Value = serde_json::from_str(&pending.output).unwrap();
    let auth_url = url::Url::parse(pending["auth_url"].as_str().unwrap()).unwrap();
    assert_eq!(
        auth_url.origin().ascii_serialization(),
        as_base,
        "the authorization server from the resource metadata was not used: {}",
        pending["auth_url"]
    );
    let query: HashMap<String, String> = auth_url.query_pairs().into_owned().collect();
    assert_eq!(
        query.get("client_id").map(String::as_str),
        Some("codape-cli")
    );
    assert_eq!(
        query.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        query.get("resource").map(String::as_str),
        Some(resource_url.as_str())
    );

    let verifier = pending_flow(&pending_path(&path), &resource_url)["code_verifier"]
        .as_str()
        .unwrap()
        .to_string();
    authenticate(
        ToolInput {
            call_id: "2".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": resource_url,
                "code": "the_code",
                "code_verifier": verifier,
            }),
        },
        &path,
    )
    .await
    .unwrap();

    let resource_request = resource_handle.join().unwrap();
    assert!(
        resource_request.starts_with("GET /.well-known/oauth-protected-resource/mcp "),
        "the path-inserted protected-resource document was not fetched: {resource_request}"
    );

    let (metadata_requests, exchange) = as_handle.join().unwrap();
    assert_eq!(metadata_requests.len(), 1, "{metadata_requests:?}");
    assert!(
        metadata_requests[0].starts_with("GET /.well-known/oauth-authorization-server "),
        "the authorization server's metadata was not fetched: {}",
        metadata_requests[0]
    );
    assert!(exchange.starts_with("POST /token "), "{exchange}");
    assert_eq!(
        form_param(&exchange, "resource").as_deref(),
        Some(resource_url.as_str())
    );
    assert_eq!(
        form_param(&exchange, "client_id").as_deref(),
        Some("codape-cli")
    );
    assert_eq!(
        form_param(&exchange, "code_verifier").as_deref(),
        Some(verifier.as_str())
    );
    assert_eq!(form_param(&exchange, "client_secret"), None);
    assert!(!exchange.to_ascii_lowercase().contains("\r\nauthorization:"));

    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let state = &store["states"][0];
    assert_eq!(state["issuer"], as_base);
    assert_eq!(state["resource"], resource_url);
    assert_eq!(state["protected_resource"]["resource"], resource_url);
    assert_eq!(
        state["protected_resource"]["authorization_servers"],
        serde_json::json!([as_base])
    );
    assert_eq!(state["client_id"], "codape-cli");
    assert!(state["client_secret"].is_null(), "{state}");
    assert!(
        store["issuer_metadata"].get(&as_base).is_some(),
        "the authorization server cache was not keyed by the issuer: {store}"
    );
}

/// RFC 7591: without a configured client id, discovery's
/// `registration_endpoint` is used, the issued credentials are persisted,
/// and both the code exchange and a later process use them — with
/// `client_secret_basic` when that is what the server advertises.
#[tokio::test]
async fn dynamic_registration_persists_a_client_used_for_basic_auth() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata = format!(
        r#"{{"issuer":"{base}","authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token","registration_endpoint":"{base}/register","token_endpoint_auth_methods_supported":["client_secret_basic"],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"]}}"#
    );
    let handle = std::thread::spawn(move || {
        let mut registrations = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST /register ") {
                registrations.push(request);
                write_response(
                    &mut stream,
                    "200 OK",
                    r#"{"client_id":"dyn-client","client_secret":"dyn-secret"}"#,
                );
            } else if request.starts_with("POST ") {
                write_response(
                    &mut stream,
                    "200 OK",
                    r#"{"access_token":"tok","expires_in":3600}"#,
                );
                return (registrations, request);
            } else {
                write_response(&mut stream, "200 OK", &metadata);
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");

    let pending = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": base }),
        },
        &path,
    )
    .await
    .unwrap();
    let _pending: serde_json::Value = serde_json::from_str(&pending.output).unwrap();

    // Registration happens before the hand-off is returned, because the
    // finishing call may run in another process.
    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(store["states"][0]["client_id"], "dyn-client", "{store}");
    assert_eq!(store["states"][0]["client_secret"], "dyn-secret");
    assert_eq!(
        store["states"][0]["token_endpoint_auth_method"],
        "client_secret_basic"
    );

    let verifier = pending_flow(&pending_path(&path), &base)["code_verifier"]
        .as_str()
        .unwrap()
        .to_string();
    authenticate(
        ToolInput {
            call_id: "2".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": base,
                "code": "the_code",
                "code_verifier": verifier,
            }),
        },
        &path,
    )
    .await
    .unwrap();

    let (registrations, exchange) = handle.join().unwrap();
    assert_eq!(
        registrations.len(),
        1,
        "a stored client was registered again"
    );
    let body = registrations[0]
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["client_name"], "Codape");
    assert_eq!(
        body["redirect_uris"],
        serde_json::json!(["http://127.0.0.1:8765/callback"])
    );
    assert_eq!(
        body["grant_types"],
        serde_json::json!(["authorization_code", "refresh_token"])
    );
    assert_eq!(body["response_types"], serde_json::json!(["code"]));
    assert_eq!(body["token_endpoint_auth_method"], "client_secret_basic");
    assert_eq!(body["code_challenge_method"], "S256");

    // The secret travels in the header, not the body.
    let credentials = <base64::engine::general_purpose::GeneralPurpose as base64::Engine>::encode(
        &base64::engine::general_purpose::STANDARD,
        "dyn-client:dyn-secret",
    );
    assert!(
        exchange.to_ascii_lowercase().contains(&format!(
            "\r\nauthorization: basic {}",
            credentials.to_ascii_lowercase()
        )),
        "the registered client was not used for basic auth: {exchange}"
    );
    assert_eq!(form_param(&exchange, "client_id"), None);
    assert_eq!(form_param(&exchange, "client_secret"), None);
}

/// `client_secret_post` is used for both the registration request and the
/// code exchange when that is the advertised method.
#[tokio::test]
async fn client_secret_post_is_used_when_advertised() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata = format!(
        r#"{{"issuer":"{base}","authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token","registration_endpoint":"{base}/register","token_endpoint_auth_methods_supported":["client_secret_post"],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"]}}"#
    );
    let handle = std::thread::spawn(move || {
        let mut registrations = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST /register ") {
                registrations.push(request);
                write_response(
                    &mut stream,
                    "200 OK",
                    r#"{"client_id":"post-client","client_secret":"post-secret"}"#,
                );
            } else if request.starts_with("POST ") {
                write_response(
                    &mut stream,
                    "200 OK",
                    r#"{"access_token":"tok","expires_in":3600}"#,
                );
                return (registrations, request);
            } else {
                write_response(&mut stream, "200 OK", &metadata);
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");

    let pending = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": base }),
        },
        &path,
    )
    .await
    .unwrap();
    let _pending: serde_json::Value = serde_json::from_str(&pending.output).unwrap();
    let verifier = pending_flow(&pending_path(&path), &base)["code_verifier"]
        .as_str()
        .unwrap()
        .to_string();
    authenticate(
        ToolInput {
            call_id: "2".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": base,
                "code": "the_code",
                "code_verifier": verifier,
            }),
        },
        &path,
    )
    .await
    .unwrap();

    let (registrations, exchange) = handle.join().unwrap();
    let registration: serde_json::Value = serde_json::from_str(
        registrations[0]
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        registration["token_endpoint_auth_method"],
        "client_secret_post"
    );
    assert_eq!(
        form_param(&exchange, "client_id").as_deref(),
        Some("post-client")
    );
    assert_eq!(
        form_param(&exchange, "client_secret").as_deref(),
        Some("post-secret")
    );
    assert!(!exchange.to_ascii_lowercase().contains("\r\nauthorization:"));
}

/// A server that does not offer S256 is refused before an authorization
/// flow is started, rather than after the user has approved one.
#[tokio::test]
async fn a_server_without_s256_is_refused() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata = format!(
        r#"{{"issuer":"{base}","authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token","code_challenge_methods_supported":["plain"]}}"#
    );
    let handle = std::thread::spawn(move || {
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("GET /.well-known/oauth-protected-resource") {
                write_response(&mut stream, "404 Not Found", "");
                continue;
            }
            write_response(&mut stream, "200 OK", &metadata);
            return request;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");
    let error = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": base }),
        },
        &path,
    )
    .await
    .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("does not support PKCE S256"),
        "the refusal was not clear: {message}"
    );
    handle.join().unwrap();
}

/// An expired metadata document is revalidated with `If-None-Match`; a
/// `304 Not Modified` reuses it and refreshes the cache lifetime instead of
/// forcing another full fetch.
#[tokio::test]
async fn expired_metadata_is_revalidated_with_if_none_match() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let metadata = format!(
        r#"{{"issuer":"{base}","authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token","token_endpoint_auth_methods_supported":["none"],"grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"]}}"#
    );
    let handle = std::thread::spawn(move || {
        let mut metadata_requests = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST ") {
                write_response(
                    &mut stream,
                    "200 OK",
                    r#"{"access_token":"tok","expires_in":3600}"#,
                );
                return (metadata_requests, request);
            }
            if request.starts_with("GET /.well-known/oauth-protected-resource") {
                write_response(&mut stream, "404 Not Found", "");
                continue;
            }
            metadata_requests.push(request);
            if metadata_requests.len() == 1 {
                write_response_with_headers(
                    &mut stream,
                    "200 OK",
                    "ETag: \"v1\"\r\nCache-Control: max-age=0\r\n",
                    &metadata,
                );
            } else {
                write_response_with_headers(
                    &mut stream,
                    "304 Not Modified",
                    "ETag: \"v1\"\r\nCache-Control: max-age=3600\r\n",
                    "",
                );
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");

    let pending = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": base }),
        },
        &path,
    )
    .await
    .unwrap();
    let _pending: serde_json::Value = serde_json::from_str(&pending.output).unwrap();

    let verifier = pending_flow(&pending_path(&path), &base)["code_verifier"]
        .as_str()
        .unwrap()
        .to_string();
    authenticate(
        ToolInput {
            call_id: "2".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": base,
                "code": "the_code",
                "code_verifier": verifier,
            }),
        },
        &path,
    )
    .await
    .unwrap();

    let (metadata_requests, exchange) = handle.join().unwrap();
    assert_eq!(metadata_requests.len(), 2, "{metadata_requests:?}");
    assert!(
        !metadata_requests[0]
            .to_ascii_lowercase()
            .contains("if-none-match"),
        "the first fetch was conditional: {}",
        metadata_requests[0]
    );
    assert!(
        metadata_requests[1]
            .to_ascii_lowercase()
            .contains("if-none-match: \"v1\""),
        "the expired document was not revalidated: {}",
        metadata_requests[1]
    );
    assert!(exchange.starts_with("POST /token "), "{exchange}");

    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        store["states"][0]["discovery_expires_at"]
            .as_i64()
            .is_some_and(|at| at > chrono::Utc::now().timestamp()),
        "the 304 did not refresh the cache lifetime: {store}"
    );
}

/// A redirect from a different flow must be refused rather than exchanged.
#[tokio::test]
async fn a_redirect_url_with_the_wrong_state_is_refused() {
    let endpoint = "http://127.0.0.1:1";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");
    authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({ "server_url": endpoint }),
        },
        &path,
    )
    .await
    .unwrap();

    let error = authenticate(
        ToolInput {
            call_id: "2".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": endpoint,
                "redirect_url": "http://localhost:8765/callback?code=abc&state=codape-wrong",
            }),
        },
        &path,
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("state does not match"),
        "unexpected error: {error}"
    );
}

/// A pasted code is exchanged instead of waiting for a callback that will
/// never come.
#[tokio::test]
async fn a_supplied_code_is_exchanged_with_the_verifier() {
    let (endpoint, server) =
        spawn_token_endpoint(r#"{"access_token":"tok","refresh_token":"ref","expires_in":3600}"#);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");

    let output = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": endpoint,
                "code": "the_code",
                "code_verifier": "the_verifier",
            }),
        },
        &path,
    )
    .await
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&output.output).unwrap();
    assert_eq!(parsed["authenticated"], true);
    assert_eq!(parsed["persisted"], true);
    // The credential itself must not be in the transcript.
    assert!(parsed.get("access_token").is_none(), "{parsed}");

    let request = server.join().unwrap();
    assert!(request.contains("code=the_code"), "{request}");
    assert!(request.contains("code_verifier=the_verifier"), "{request}");
    assert!(
        request.contains("grant_type=authorization_code"),
        "{request}"
    );

    // The exchange is worthless if the token does not reach the shared
    // store, so the write is part of what is being checked.
    let store: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(store["states"][0]["access_token"], "tok");
    assert_eq!(store["states"][0]["refresh_token"], "ref");
}

#[tokio::test]
async fn a_failed_save_is_reported_not_swallowed() {
    let (endpoint, _server) =
        spawn_token_endpoint(r#"{"access_token":"tok","refresh_token":"ref","expires_in":3600}"#);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");
    std::fs::write(&path, "corrupt").unwrap();

    let output = authenticate(
        ToolInput {
            call_id: "1".into(),
            name: "McpAuth".into(),
            arguments: serde_json::json!({
                "server_url": endpoint,
                "code": "the_code",
                "code_verifier": "the_verifier",
            }),
        },
        &path,
    )
    .await
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&output.output).unwrap();
    assert_eq!(parsed["persisted"], false);
    assert!(
        parsed["note"]
            .as_str()
            .unwrap()
            .contains("could not be saved"),
        "{parsed}"
    );
}

#[test]
fn persisted_tokens_use_the_shape_the_mcp_manager_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");

    persist_token_at(
        &path,
        "http://mcp.example",
        "client1",
        "tok",
        3600,
        Some("ref"),
    )
    .unwrap();
    // Second server: the first entry has to survive.
    persist_token_at(&path, "http://other.example", "client1", "tok2", 60, None).unwrap();

    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let states = raw["states"].as_array().unwrap();
    assert_eq!(states.len(), 2);
    let entry = states
        .iter()
        .find(|s| s["server_url"] == "http://mcp.example")
        .unwrap();
    assert_eq!(entry["client_id"], "client1");
    assert_eq!(entry["access_token"], "tok");
    assert_eq!(entry["refresh_token"], "ref");
    assert!(entry["expires_at"].as_i64().unwrap() > chrono::Utc::now().timestamp());
    assert!(entry["client_secret"].is_null());
}

#[test]
fn an_unreadable_store_is_reported_rather_than_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp_tokens.json");
    std::fs::write(&path, "not json at all").unwrap();

    let result = persist_token_at(&path, "http://mcp.example", "client1", "tok", 3600, None);
    assert!(result.is_err(), "a corrupt store was silently replaced");
    // And the corrupt file is still there for the user to look at.
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json at all");
}

fn read_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let count = stream.read(&mut chunk).unwrap();
        if count == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..count]);
        let text = String::from_utf8_lossy(&request);
        if let Some(head_end) = text.find("\r\n\r\n") {
            let length = text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if request.len() >= head_end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

fn write_response(stream: &mut std::net::TcpStream, status: &str, body: &str) {
    write_response_with_headers(stream, status, "", body);
}

fn write_response_with_headers(
    stream: &mut std::net::TcpStream,
    status: &str,
    headers: &str,
    body: &str,
) {
    use std::io::Write;
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).unwrap();
    stream.flush().unwrap();
}

/// A URL-encoded form field in a captured HTTP request.
fn form_param(request: &str, key: &str) -> Option<String> {
    let body = request.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    url::form_urlencoded::parse(body.as_bytes())
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

/// A token endpoint that also answers (with 404) the discovery probes a
/// real server URL receives, and records the token request it was sent.
fn spawn_token_endpoint(body: &'static str) -> (String, std::thread::JoinHandle<String>) {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST ") {
                write_response(&mut stream, "200 OK", body);
                return request;
            }
            // A `.well-known` probe: this server publishes no metadata.
            write_response(&mut stream, "404 Not Found", "");
        }
    });
    (format!("http://{address}"), handle)
}
