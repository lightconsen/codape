//! Two machines sharing a session through the rendezvous service.
//!
//! The local `TeleportManager` shares into a directory, which only works on one
//! machine. This runs the real service on a loopback port and drives it with
//! the client the CLI uses, so the whole path — upload, token, join, list,
//! revoke — is exercised across two managers that share nothing but the URL.

use std::path::PathBuf;

use codape_bridge::teleport::{TeleportError, TeleportManager, TeleportRendezvous};
use codape_core::state::SessionState;
use codape_core::types::Message;
use codape_server::teleport::TeleportService;

fn session() -> SessionState {
    let mut state = SessionState::new(PathBuf::from("/work/shared"));
    state.title = Some("a shared session".to_string());
    state.messages.push(Message::user("what changed?"));
    state.messages.push(Message::assistant("two files"));
    state
}

/// Start the service on a free loopback port and return its base URL.
async fn start_service() -> String {
    let service = TeleportService::new(0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let address = listener.local_addr().expect("local address");
    tokio::spawn(async move {
        let _ = service.run_on(listener).await;
    });
    format!("http://{address}")
}

/// The service started with a token list, as `codape teleport-service` does
/// when `CODAPE_API_KEYS` is set.
async fn start_service_with_token(token: &str) -> String {
    let service = codape_server::teleport::TeleportService::new(0)
        .with_auth(codape_server::ServiceAuth::new([token.to_string()]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let address = listener.local_addr().expect("local address");
    tokio::spawn(async move {
        let _ = service.run_on(listener).await;
    });
    format!("http://{address}")
}

/// The defect this pair of tests exists for.
///
/// The service authenticated every request while the client sent no
/// `Authorization` header at all, so a rendezvous started with tokens was
/// unreachable from `/teleport --share` — and the failure read
/// `sharing failed (401 Unauthorized)`, which names a status and hides the fix.
#[tokio::test]
async fn an_anonymous_client_is_refused_and_told_what_to_send() {
    let base = start_service_with_token("teleport-key").await;
    let anonymous = TeleportManager::new().with_rendezvous(TeleportRendezvous::new(&base));

    let error = anonymous
        .share(&session())
        .await
        .expect_err("a service with a token must not accept an anonymous share");
    let message = error.to_string();
    assert!(message.contains("401"), "{message}");
    assert!(
        message.contains("Authorization"),
        "the service's own instruction must reach the caller, not just the status: {message}"
    );
}

/// With the token presented — the way `from_env` resolves it from
/// `CODAPE_TELEPORT_TOKEN` or the service's key list — the whole flow works
/// against an authenticated service.
#[tokio::test]
async fn a_client_with_the_service_token_shares_joins_lists_and_revokes() {
    let base = start_service_with_token("teleport-key").await;
    let share_side = TeleportManager::new()
        .with_rendezvous(TeleportRendezvous::new(&base).with_token("teleport-key"));
    let join_side = TeleportManager::new()
        .with_rendezvous(TeleportRendezvous::new(&base).with_token("teleport-key"));

    let token = share_side
        .share(&session())
        .await
        .expect("a bearer token opens the service");
    let joined = join_side.join(&token).await.expect("join");
    assert_eq!(joined.messages.len(), 2);
    assert_eq!(join_side.list().await.expect("list").len(), 1);
    assert!(join_side.revoke(&token).await.expect("revoke"));
}

/// A wrong token is a different answer from a missing one, and neither is
/// reported as a missing share.
#[tokio::test]
async fn a_wrong_token_is_refused_rather_than_empty() {
    let base = start_service_with_token("teleport-key").await;
    let wrong =
        TeleportManager::new().with_rendezvous(TeleportRendezvous::new(&base).with_token("nope"));
    let error = wrong
        .list()
        .await
        .expect_err("the wrong token must not list shares");
    let message = error.to_string();
    assert!(message.contains("403"), "{message}");
    assert!(message.contains("invalid token"), "{message}");
}

#[tokio::test]
async fn a_session_shared_on_one_machine_joins_on_another() {
    let base = start_service().await;
    let share_side = TeleportManager::new().with_rendezvous(TeleportRendezvous::new(&base));
    let join_side = TeleportManager::new().with_rendezvous(TeleportRendezvous::new(&base));

    let token = share_side.share(&session()).await.expect("share");
    assert!(!token.is_empty());

    let joined = join_side.join(&token).await.expect("join");
    assert_eq!(joined.messages.len(), 2);
    assert_eq!(joined.title.as_deref(), Some("a shared session"));
    assert_eq!(joined.cwd, PathBuf::from("/work/shared"));
}

#[tokio::test]
async fn the_service_lists_a_share_with_its_session_and_revocation_ends_it() {
    let base = start_service().await;
    let manager = TeleportManager::new().with_rendezvous(TeleportRendezvous::new(&base));

    let token = manager.share(&session()).await.expect("share");
    let shares = manager.list().await.expect("list");
    assert_eq!(shares.len(), 1);
    assert_eq!(shares[0].token, token);
    assert!(shares[0].session_id.is_some(), "{shares:?}");
    assert!(shares[0].created_at.is_some(), "{shares:?}");

    assert!(manager.revoke(&token).await.expect("revoke"));
    assert!(!manager.revoke(&token).await.expect("second revoke"));
    assert!(manager.list().await.expect("list").is_empty());
    assert!(matches!(
        manager.join(&token).await,
        Err(TeleportError::SessionNotFound(_))
    ));
}

#[tokio::test]
async fn an_unknown_token_is_not_found_rather_than_an_error() {
    let base = start_service().await;
    let manager = TeleportManager::new().with_rendezvous(TeleportRendezvous::new(&base));
    assert!(matches!(
        manager.join("0123456789abcdef0123456789abcdef").await,
        Err(TeleportError::SessionNotFound(_))
    ));
}

#[tokio::test]
async fn an_unreachable_service_is_reported_as_a_service_error() {
    let manager =
        TeleportManager::new().with_rendezvous(TeleportRendezvous::new("http://127.0.0.1:9"));
    assert!(matches!(
        manager.share(&session()).await,
        Err(TeleportError::Service(_))
    ));
}
