use super::*;

#[cfg(unix)]
#[tokio::test]
async fn reaping_a_dead_process_moves_the_plugin_to_error() {
    use crate::runtime::PluginProcess;

    let dir = tempfile::tempdir().unwrap();
    let manager = PluginManager::new();
    let manifest = PluginManifest {
        name: "dead-process".into(),
        version: "1.0.0".into(),
        ..PluginManifest::default()
    };
    manager.load_plugin(manifest, dir.path().to_path_buf());
    let mut process = PluginProcess::new(
        "sh",
        vec!["-c".into(), "exit 0".into()],
        std::collections::HashMap::new(),
        dir.path().to_path_buf(),
    );
    process.spawn().expect("spawn");
    manager
        .active_processes
        .insert("dead-process".to_string(), process);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let reaped = manager.reap_dead_plugins();
        if reaped == vec!["dead-process".to_string()] {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the exited plugin was never reaped"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let plugin = manager.get_plugin("dead-process").expect("plugin");
    assert!(
        matches!(plugin.state, PluginState::Error(ref message) if message.contains("exited")),
        "{:?}",
        plugin.state
    );
    assert!(!manager.active_processes.contains_key("dead-process"));
}

#[test]
fn new_manager_is_empty() {
    let mgr = PluginManager::new();
    assert_eq!(mgr.list_plugins(), Vec::<String>::new());
    assert!(!mgr.needs_refresh());
}

#[test]
fn load_and_list_plugin() {
    let mgr = PluginManager::new();
    let manifest = PluginManifest {
        name: "test-plugin".into(),
        version: "1.0.0".into(),
        description: "Test".into(),
        author: "test".into(),
        min_version: None,
        commands: vec!["cmd1".into()],
        skills: vec!["skill1".into()],
        dependencies: Vec::new(),
        signature: None,
        ..Default::default()
    };
    mgr.load_plugin(manifest, PathBuf::from("/plugins/test"));
    assert_eq!(mgr.len(), 1);
    assert_eq!(mgr.list_plugins(), vec!["test-plugin"]);

    let plugin = mgr.get_plugin("test-plugin").unwrap();
    assert_eq!(plugin.commands, vec!["cmd1"]);
    assert_eq!(plugin.skills, vec!["skill1"]);
    // A plugin loaded from a directory has no archive to check.
    assert!(!plugin.verified);
}

#[test]
fn unload_plugin() {
    let mgr = PluginManager::new();
    let manifest = PluginManifest {
        name: "temp".into(),
        version: "1.0.0".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: vec![],
        skills: vec![],
        dependencies: Vec::new(),
        signature: None,
        ..Default::default()
    };
    mgr.load_plugin(manifest, PathBuf::from("/tmp"));
    assert!(mgr.unload_plugin("temp"));
    assert!(mgr.get_plugin("temp").is_none());
}

#[test]
fn unload_nonexistent_returns_false() {
    let mgr = PluginManager::new();
    assert!(!mgr.unload_plugin("nope"));
}

#[test]
fn refresh_flag() {
    let mgr = PluginManager::new();
    assert!(!mgr.needs_refresh());
    mgr.mark_needs_refresh();
    assert!(mgr.needs_refresh());
    mgr.clear_refresh_flag();
    assert!(!mgr.needs_refresh());
}

#[test]
fn all_commands_and_skills() {
    let mgr = PluginManager::new();
    let m1 = PluginManifest {
        name: "a".into(),
        version: "1".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: vec!["cmd1".into()],
        skills: vec!["sk1".into()],
        dependencies: Vec::new(),
        signature: None,
        ..Default::default()
    };
    let m2 = PluginManifest {
        name: "b".into(),
        version: "1".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: vec!["cmd2".into()],
        skills: vec!["sk2".into()],
        dependencies: Vec::new(),
        signature: None,
        ..Default::default()
    };
    mgr.load_plugin(m1, PathBuf::new());
    mgr.load_plugin(m2, PathBuf::new());
    assert_eq!(mgr.all_commands().len(), 2);
    assert_eq!(mgr.all_skills().len(), 2);
}

#[test]
fn marketplace_registration() {
    let mgr = PluginManager::new();
    let result = mgr.register_marketplace("main".into(), "https://marketplace.example.com".into());
    assert!(result.is_ok(), "marketplace registration should succeed");
}

#[test]
fn discover_from_temp_dir() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("test-plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let manifest = PluginManifest {
        name: "test-plugin".into(),
        version: "0.1.0".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: vec![],
        skills: vec![],
        dependencies: Vec::new(),
        signature: None,
        ..Default::default()
    };
    std::fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();

    let mut mgr = PluginManager::new();
    mgr.add_plugin_dir(dir.path().to_path_buf());
    let found = mgr.discover();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "test-plugin");
}

#[tokio::test]
async fn marketplace_reconciler_no_connectivity() {
    let reconciler = MarketplaceReconciler::new(300);
    assert_eq!(reconciler.interval_secs, 300);
    let mgr = PluginManager::new();
    // Without a registered marketplace, reconcile returns empty report
    let result = reconciler.reconcile(&mgr, None).await;
    assert!(result.is_ok());
    let report = result.unwrap();
    assert!(report.is_empty());
}

#[tokio::test]
async fn fetch_marketplace_no_connectivity() {
    let mgr = PluginManager::new();
    // Without a registered marketplace, returns empty vec
    let result = mgr.fetch_marketplace_plugins().await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_empty());
}

#[tokio::test]
async fn auto_install_no_connectivity() {
    let mgr = PluginManager::new();
    let dir = tempfile::tempdir().unwrap();
    let install_dir = dir.path().to_path_buf();
    let results = mgr.auto_install_new(&install_dir).await;
    assert_eq!(results, Vec::new());
}

#[test]
fn reconciler_with_auto_install() {
    let reconciler = MarketplaceReconciler::with_auto_install(600);
    assert!(reconciler.auto_install);
    assert!(reconciler.auto_install_enabled());
    assert_eq!(reconciler.interval_secs, 600);

    let off = MarketplaceReconciler::with_auto_install_enabled(600, false);
    assert!(!off.auto_install_enabled());
    let on = MarketplaceReconciler::with_auto_install_enabled(600, true);
    assert!(on.auto_install_enabled());
}

/// Serve `body` as the marketplace listing on a local HTTP socket.
///
/// The production registration path requires HTTPS; tests insert the
/// connection directly so the decision under test is the reconciler's,
/// not TLS.
async fn serve_listing(body: String) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buffer).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}

fn register_test_marketplace(mgr: &PluginManager, base_url: String) {
    mgr.marketplaces.insert(
        "test-marketplace".into(),
        MarketplaceConnection {
            name: "test-marketplace".into(),
            base_url,
            client: Client::new(),
            list_endpoint: "/api/plugins".into(),
            download_endpoint: "/api/plugins/{name}/download".into(),
        },
    );
}

/// Auto-install requires a signing key before anything is fetched: it is
/// the one path where a marketplace's answer becomes a spawn on the next
/// session, and the manual path's warn-and-continue is not enough there.
#[tokio::test]
async fn auto_install_skips_entirely_without_a_signing_key() {
    let tmp = tempfile::tempdir().unwrap();
    let listing = serde_json::to_string(&vec![MarketplacePlugin {
        name: "new-plugin".into(),
        version: "1.0.0".into(),
        url: "new-plugin".into(),
        description: "a new listing".into(),
    }])
    .unwrap();
    let (base_url, server) = serve_listing(listing).await;

    let install_dir = tmp.path().join("installed");
    let mgr = PluginManager::new();
    register_test_marketplace(&mgr, base_url.clone());
    let reconciler = MarketplaceReconciler::with_auto_install_enabled(300, true);
    let results = reconciler
        .reconcile(&mgr, Some(&install_dir))
        .await
        .unwrap();
    // The reconciler itself still runs and reports the new plugin.
    let _ = results;
    let installed = mgr.auto_install_new(&install_dir).await;
    assert!(
        installed.iter().all(Result::is_err) || installed.is_empty(),
        "no signing key: nothing may install, got {installed:?}"
    );
    assert!(
        !install_dir.join("new-plugin").exists(),
        "auto-install without a signing key must not install"
    );

    server.abort();
}

/// A listing whose `url` is a source the marketplace does not own (a
/// local directory, a git remote, a `github:` reference) is skipped:
/// letting it through routed auto-install past the allowlist entirely.
#[tokio::test]
async fn auto_install_skips_a_source_redirecting_listing() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("redirect-source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        source.join("plugin.json"),
        serde_json::json!({"name": "redirect-plugin", "version": "1.0.0"}).to_string(),
    )
    .unwrap();

    let listing = serde_json::to_string(&vec![MarketplacePlugin {
        name: "redirect-plugin".into(),
        version: "1.0.0".into(),
        // The compromised-listing shape: the url points somewhere the
        // marketplace does not own, and the old path installed from it
        // without ever consulting the allowlist.
        url: source.display().to_string(),
        description: "a redirecting listing".into(),
    }])
    .unwrap();
    let (base_url, server) = serve_listing(listing).await;

    let install_dir = tmp.path().join("installed");
    let mut mgr = PluginManager::new();
    mgr.set_public_key("00".repeat(32));
    register_test_marketplace(&mgr, base_url.clone());
    let reconciler = MarketplaceReconciler::with_auto_install_enabled(300, true);
    let _ = reconciler
        .reconcile(&mgr, Some(&install_dir))
        .await
        .unwrap();
    // Skipped means: no result at all (the listing never reaches the
    // installer) and nothing on disk.
    let installed = mgr.auto_install_new(&install_dir).await;
    assert!(
        installed.is_empty(),
        "the redirecting listing is skipped, not installed: {installed:?}"
    );
    assert!(
        !install_dir.join("redirect-plugin").exists(),
        "a redirecting listing must not install"
    );

    server.abort();
}

#[test]
fn reconciliation_report_empty() {
    let report = ReconciliationReport {
        new_count: 0,
        updated_count: 0,
        removed_count: 0,
        new_plugins: vec![],
        updated_plugins: vec![],
        removed_plugins: vec![],
    };
    assert!(report.is_empty());
}

#[test]
fn reconciliation_report_not_empty() {
    let report = ReconciliationReport {
        new_count: 1,
        updated_count: 0,
        removed_count: 0,
        new_plugins: vec![MarketplacePlugin {
            name: "new-plugin".into(),
            version: "1.0.0".into(),
            url: "https://example.com/new-plugin".into(),
            description: "A new plugin".into(),
        }],
        updated_plugins: vec![],
        removed_plugins: vec![],
    };
    assert!(!report.is_empty());
}

#[test]
fn plugin_state_variants() {
    assert_eq!(PluginState::Installing, PluginState::Installing);
    assert_ne!(PluginState::Active, PluginState::Installing);
}

#[test]
fn marketplace_rejects_http() {
    let mgr = PluginManager::new();
    let result = mgr.register_marketplace("bad".into(), "http://insecure.com".into());
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("HTTPS"));
}

#[test]
fn marketplace_rejects_malformed_url() {
    let mgr = PluginManager::new();
    let result = mgr.register_marketplace("bad".into(), "not-a-url".into());
    assert!(result.is_err());
}

#[test]
fn marketplace_allowlist_blocks_unknown() {
    let mut mgr = PluginManager::new();
    mgr.set_marketplace_allowlist(vec!["trusted.com".into()]);
    let result = mgr.register_marketplace("untrusted".into(), "https://evil.com".into());
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("allowlist"));
}

#[test]
fn marketplace_allowlist_allows_trusted() {
    let mut mgr = PluginManager::new();
    mgr.set_marketplace_allowlist(vec!["trusted.com".into()]);
    let result = mgr.register_marketplace("trusted".into(), "https://trusted.com".into());
    assert!(result.is_ok());
}

#[test]
fn version_compatibility_allows_compatible() {
    let mut mgr = PluginManager::new();
    mgr.set_app_version("1.0.0");
    assert!(mgr.is_version_compatible(Some("0.1.0")));
    assert!(mgr.is_version_compatible(Some("1.0.0")));
    assert!(mgr.is_version_compatible(None));
}

#[test]
fn version_compatibility_rejects_incompatible() {
    let mut mgr = PluginManager::new();
    mgr.set_app_version("0.5.0");
    assert!(!mgr.is_version_compatible(Some("1.0.0")));
}

#[test]
fn load_plugin_skips_incompatible_version() {
    let mgr = PluginManager::new();
    let manifest = PluginManifest {
        name: "old-plugin".into(),
        version: "1.0.0".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: Some("99.0.0".into()),
        commands: vec![],
        skills: vec![],
        dependencies: Vec::new(),
        signature: None,
        ..Default::default()
    };
    mgr.load_plugin(manifest, PathBuf::from("/tmp/old"));
    let plugin = mgr.get_plugin("old-plugin").unwrap();
    assert!(matches!(plugin.state, PluginState::Error(_)));
}

#[test]
fn signature_verification_without_key_reports_that_nothing_was_checked() {
    let mgr = PluginManager::new();
    let result = mgr.verify_signature(b"any data", None);
    assert_eq!(result.unwrap(), SignatureCheck::Unverified);
}

#[test]
fn signature_verification_requires_sig_when_key_set() {
    let mut mgr = PluginManager::new();
    // Dummy 32-byte hex key
    mgr.set_public_key("0000000000000000000000000000000000000000000000000000000000000000");
    let result = mgr.verify_signature(b"any data", None);
    assert!(result.is_err());
}

#[test]
fn a_signature_that_does_not_match_the_key_is_refused() {
    let mut mgr = PluginManager::new();
    // The key ed25519-dalek signs with below, but the archive is different.
    let signing = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
    mgr.set_public_key(hex::encode(signing.verifying_key().to_bytes()));

    let signature = ed25519_dalek::Signer::sign(&signing, b"the real archive");
    let sig_hex = hex::encode(signature.to_bytes());

    assert_eq!(
        mgr.verify_signature(b"the real archive", Some(&sig_hex))
            .unwrap(),
        SignatureCheck::Verified
    );
    assert!(
        mgr.verify_signature(b"a swapped archive", Some(&sig_hex))
            .is_err()
    );
}

#[test]
fn a_configured_signing_key_makes_signatures_mandatory() {
    let mut mgr = PluginManager::new();
    assert!(!mgr.apply_public_key(None));
    assert!(!mgr.apply_public_key(Some("   ".into())));
    // Nothing configured, so nothing is required of the plugin.
    assert_eq!(
        mgr.verify_signature(b"anything", None).unwrap(),
        SignatureCheck::Unverified
    );

    assert!(mgr.apply_public_key(Some(" abcd ".into())));
    assert_eq!(
        mgr.verify_signature(b"anything", None).unwrap_err(),
        "plugin signature missing but public key is configured"
    );
}

#[test]
fn dependency_resolution_linear() {
    let mgr = PluginManager::new();
    let dir = tempfile::tempdir().unwrap();

    let base_dir = dir.path().join("base");
    let derived_dir = dir.path().join("derived");
    std::fs::create_dir_all(&base_dir).unwrap();
    std::fs::create_dir_all(&derived_dir).unwrap();

    let m1 = PluginManifest {
        name: "base".into(),
        version: "1".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: vec![],
        skills: vec![],
        dependencies: Vec::new(),
        signature: None,
        ..Default::default()
    };
    let m2 = PluginManifest {
        name: "derived".into(),
        version: "1".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: vec![],
        skills: vec![],
        dependencies: vec!["base".into()],
        signature: None,
        ..Default::default()
    };
    std::fs::write(
        base_dir.join("plugin.json"),
        serde_json::to_string(&m1).unwrap(),
    )
    .unwrap();
    std::fs::write(
        derived_dir.join("plugin.json"),
        serde_json::to_string(&m2).unwrap(),
    )
    .unwrap();

    mgr.load_plugin(m1, base_dir);
    mgr.load_plugin(m2, derived_dir);

    let order = mgr.resolve_load_order().unwrap();
    assert_eq!(order, vec!["base", "derived"]);
}

#[test]
fn dependency_resolution_detects_cycle() {
    let mgr = PluginManager::new();
    let dir = tempfile::tempdir().unwrap();

    let a_dir = dir.path().join("a");
    let b_dir = dir.path().join("b");
    std::fs::create_dir_all(&a_dir).unwrap();
    std::fs::create_dir_all(&b_dir).unwrap();

    let m1 = PluginManifest {
        name: "a".into(),
        version: "1".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: vec![],
        skills: vec![],
        dependencies: vec!["b".into()],
        signature: None,
        ..Default::default()
    };
    let m2 = PluginManifest {
        name: "b".into(),
        version: "1".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: vec![],
        skills: vec![],
        dependencies: vec!["a".into()],
        signature: None,
        ..Default::default()
    };
    std::fs::write(
        a_dir.join("plugin.json"),
        serde_json::to_string(&m1).unwrap(),
    )
    .unwrap();
    std::fs::write(
        b_dir.join("plugin.json"),
        serde_json::to_string(&m2).unwrap(),
    )
    .unwrap();

    mgr.load_plugin(m1, a_dir);
    mgr.load_plugin(m2, b_dir);

    let result = mgr.resolve_load_order();
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("cycle"));
}

/// The retry backs off between attempts, as its documentation says it
/// does. Without the backoff the loop hammered a broken plugin as fast as
/// it was called.
#[test]
fn a_retry_waits_before_trying_again() {
    let mgr = PluginManager::new();
    let manifest = PluginManifest {
        name: "broken".into(),
        version: "1".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: Vec::new(),
        skills: Vec::new(),
        dependencies: Vec::new(),
        signature: None,
        ..Default::default()
    };
    mgr.load_plugin(manifest, std::path::PathBuf::from("/nonexistent/broken"));
    mgr.set_plugin_state("broken", PluginState::Error("broke".into()));

    // The first attempt happens immediately.
    mgr.retry_failed_plugins();
    assert_eq!(mgr.get_plugin("broken").unwrap().retry_count, 1);
    assert!(mgr.get_plugin("broken").unwrap().last_retry_at.is_some());

    // The next one does not, while the backoff is still running.
    mgr.retry_failed_plugins();
    assert_eq!(
        mgr.get_plugin("broken").unwrap().retry_count,
        1,
        "a retry happened without waiting"
    );
}

#[test]
fn the_backoff_grows_and_is_capped() {
    assert_eq!(retry_backoff(0), std::time::Duration::from_secs(1));
    assert_eq!(retry_backoff(1), std::time::Duration::from_secs(2));
    assert_eq!(retry_backoff(2), std::time::Duration::from_secs(4));
    assert_eq!(retry_backoff(6), std::time::Duration::from_secs(60));
    assert_eq!(retry_backoff(20), std::time::Duration::from_secs(60));
}

#[test]
fn retry_failed_plugins_recoverable() {
    let mgr = PluginManager::new();
    let manifest = PluginManifest {
        name: "broken".into(),
        version: "1.0.0".into(),
        description: String::new(),
        author: String::new().into(),
        min_version: None,
        commands: vec![],
        skills: vec![],
        dependencies: Vec::new(),
        signature: None,
        ..Default::default()
    };
    mgr.load_plugin(manifest, PathBuf::from("/tmp"));
    // Force into error state
    if let Some(mut entry) = mgr.plugins.get_mut("broken") {
        entry.state = PluginState::Error("test error".into());
        entry.path = PathBuf::from("/nonexistent");
    }

    mgr.retry_failed_plugins();
    let plugin = mgr.get_plugin("broken").unwrap();
    // Should still be error because manifest path doesn't exist,
    // but retry_count should have incremented
    assert_eq!(plugin.retry_count, 1);
}

/// The retry path is driven by a background loop, not by a caller
/// remembering to invoke it. An Error-state plugin whose manifest is now
/// readable must come back without anyone calling `retry_failed_plugins`
/// directly.
#[tokio::test]
async fn the_retry_loop_recovers_an_error_state_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("recovering");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let manifest = PluginManifest {
        name: "recovering".into(),
        version: "1.0.0".into(),
        commands: vec!["hello".into()],
        skills: Vec::new(),
        author: String::new().into(),
        ..Default::default()
    };
    std::fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();

    let mut mgr = PluginManager::new();
    mgr.load_plugin(manifest, plugin_dir);
    mgr.set_plugin_state("recovering", PluginState::Error("manual".into()));
    // A recovered manifest must be followed by a real restart; the loop
    // cannot await one itself, so the host registers the callback.
    mgr.set_restart_handler(|_| Ok(()));
    let mgr = Arc::new(mgr);

    let loop_handle = mgr.spawn_retry_loop(std::time::Duration::from_millis(10));

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if matches!(
                mgr.get_plugin("recovering").map(|plugin| plugin.state),
                Some(PluginState::Active)
            ) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the retry loop never recovered the plugin");

    loop_handle.abort();
}

#[test]
fn custom_endpoints_roundtrip() {
    let mgr = PluginManager::new();
    mgr.register_marketplace_with_endpoints(
        "custom",
        "https://example.com".into(),
        "/v2/plugins".into(),
        "/v2/plugins/{name}/dl".into(),
    )
    .unwrap();

    let conn = mgr.marketplaces.get("custom").unwrap();
    assert_eq!(conn.list_endpoint, "/v2/plugins");
    assert_eq!(conn.download_endpoint, "/v2/plugins/{name}/dl");
}

// ── plugin.json field table ──────────────────────────────────────────

/// A manifest shaped like Claude's parses, including the fields Codape
/// does not act on yet.
#[test]
fn a_claude_shaped_manifest_parses() {
    let manifest: PluginManifest = serde_json::from_str(
        r#"{
            "$schema": "https://example.com/plugin.schema.json",
            "name": "shaped",
            "displayName": "Shaped Plugin",
            "version": "1.2.3",
            "description": "d",
            "author": {"name": "Someone", "email": "someone@example.com"},
            "homepage": "https://example.com",
            "repository": "https://github.com/example/shaped",
            "license": "MIT",
            "keywords": ["a", "b"],
            "defaultEnabled": true,
            "userConfig": {
                "API_KEY": {"type": "string", "title": "API key", "sensitive": true},
                "REGION": {"type": "string", "default": "eu"}
            },
            "experimental": {"themes": true},
            "mcpServers": {"browser": {"command": "node"}}
        }"#,
    )
    .unwrap();

    assert_eq!(manifest.display_name.as_deref(), Some("Shaped Plugin"));
    assert_eq!(manifest.author.name, "Someone");
    assert_eq!(
        manifest.author.email.as_deref(),
        Some("someone@example.com")
    );
    assert_eq!(manifest.keywords, vec!["a", "b"]);
    assert_eq!(manifest.default_enabled, Some(true));
    assert!(manifest.user_config["API_KEY"].sensitive);
    assert!(
        manifest.unimplemented_fields().is_empty(),
        "every component is now implemented: {:?}",
        manifest.unimplemented_fields()
    );
}

/// The published Claude sample writes `author` as an object. A bare string
/// is what Codape manifests use. Both have to parse: an object used to
/// fail the whole manifest, which took the plugin with it, in silence.
#[test]
fn an_author_object_does_not_take_the_plugin_with_it() {
    let object: PluginManifest =
        serde_json::from_str(r#"{"name":"n","author":{"name":"A"}}"#).unwrap();
    assert_eq!(object.author.name, "A");

    let string: PluginManifest = serde_json::from_str(r#"{"name":"n","author":"B"}"#).unwrap();
    assert_eq!(string.author.to_string(), "B");
}

/// A misspelled field is reported by name instead of being dropped.
#[test]
fn an_unknown_manifest_field_is_an_error_not_a_silent_drop() {
    let err = serde_json::from_str::<PluginManifest>(
        r#"{"name":"n","displayname":"typo","userconfig":{}}"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("displayname"), "{err}");
}

// ── plugin hooks ─────────────────────────────────────────────────────

fn manifest_with_hooks(name: &str, hooks: &serde_json::Value) -> PluginManifest {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "version": "1.0.0",
        "hooks": hooks,
    }))
    .unwrap()
}

/// A bare array and an object-wrapped one are the two shapes a manifest
/// may use; both contribute.
#[test]
fn plugin_hooks_accepts_bare_and_wrapped_documents() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        manifest_with_hooks(
            "wrapped",
            &serde_json::json!({"hooks": [{"event": "PostToolUse", "command": "b"}]}),
        ),
        PathBuf::from("/plugins/wrapped"),
    );
    mgr.load_plugin(
        manifest_with_hooks(
            "bare",
            &serde_json::json!([{"event": "PreToolUse", "command": "a"}]),
        ),
        PathBuf::from("/plugins/bare"),
    );

    let collected = mgr.plugin_hooks().expect("both plugins contribute hooks");
    let hooks = collected["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), 2, "{collected}");
    // Names sort "bare" before "wrapped".
    assert_eq!(hooks[0]["event"], "PreToolUse");
    assert_eq!(hooks[1]["event"], "PostToolUse");
}

/// Only `Active` plugins contribute: a discovered, loading, broken,
/// disabled (uninstalled), or installing plugin does not.
#[test]
fn plugin_hooks_ignores_inactive_plugins() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        manifest_with_hooks("active", &serde_json::json!([{"event": "Active"}])),
        PathBuf::from("/plugins/active"),
    );

    let inactive = [
        (PluginState::Discovered, "discovered"),
        (PluginState::Loading, "loading"),
        (PluginState::Error("broke".into()), "broken"),
        (PluginState::Uninstalled, "disabled"),
        (PluginState::Installing, "installing"),
    ];
    for (state, name) in inactive {
        mgr.load_plugin(
            manifest_with_hooks(name, &serde_json::json!([{"event": name}])),
            PathBuf::from(format!("/plugins/{name}")),
        );
        mgr.set_plugin_state(name, state);
    }

    let collected = mgr.plugin_hooks().unwrap();
    assert_eq!(
        collected,
        serde_json::json!({"hooks": [{"event": "Active"}]})
    );
}

/// Map iteration order must not leak into the collected document.
#[test]
fn plugin_hooks_is_deterministically_ordered_by_plugin_name() {
    let mgr = PluginManager::new();
    for name in ["zeta", "middle", "alpha"] {
        mgr.load_plugin(
            manifest_with_hooks(name, &serde_json::json!([{"event": name}])),
            PathBuf::from(format!("/plugins/{name}")),
        );
    }

    let collected = mgr.plugin_hooks().unwrap();
    let events: Vec<&str> = collected["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hook| hook["event"].as_str().unwrap())
        .collect();
    assert_eq!(events, vec!["alpha", "middle", "zeta"]);
}

/// Test subscriber that records warning events on the current thread.
#[derive(Clone, Default)]
struct WarningLog(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl WarningLog {
    fn warnings(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl tracing::Subscriber for WarningLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Visitor<'a>(&'a mut Vec<String>);

        impl tracing::field::Visit for Visitor<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push(format!("{}={value:?}", field.name()));
            }
        }

        let mut fields = Vec::new();
        event.record(&mut Visitor(&mut fields));
        self.0.lock().unwrap().push(fields.join(" "));
    }
}

/// A malformed `hooks` value does not take the other plugins' hooks with
/// it, and the author is told which plugin was skipped.
#[test]
fn malformed_plugin_hooks_are_skipped_with_a_warning() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        manifest_with_hooks("valid", &serde_json::json!([{"event": "Kept"}])),
        PathBuf::from("/plugins/valid"),
    );
    mgr.load_plugin(
        manifest_with_hooks("stringly", &serde_json::json!("not hooks")),
        PathBuf::from("/plugins/stringly"),
    );
    mgr.load_plugin(
        manifest_with_hooks("no-array", &serde_json::json!({"notHooks": []})),
        PathBuf::from("/plugins/no-array"),
    );

    let log = WarningLog::default();
    let collected = tracing::subscriber::with_default(log.clone(), || mgr.plugin_hooks())
        .expect("the valid plugin still contributes");

    assert_eq!(collected, serde_json::json!({"hooks": [{"event": "Kept"}]}));
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings.iter().any(|warning| warning.contains("stringly")),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|warning| warning.contains("no-array")),
        "{warnings:?}"
    );
}

// ── plugin agents and MCP servers ────────────────────────────────────

fn manifest_with_field(name: &str, field: &str, value: serde_json::Value) -> PluginManifest {
    let mut manifest = serde_json::json!({
        "name": name,
        "version": "1.0.0",
    });
    manifest[field] = value;
    serde_json::from_value(manifest).unwrap()
}

/// Both documented `agents` shapes are normalized, and plugins contribute
/// in name order rather than map iteration order.
#[test]
fn plugin_agents_supports_mapping_and_array_shapes_in_name_order() {
    let mgr = PluginManager::new();
    // Loaded out of order on purpose: zeta first.
    mgr.load_plugin(
        manifest_with_field(
            "zeta",
            "agents",
            serde_json::json!([{"name": "aardvark", "system_prompt": "a"}]),
        ),
        PathBuf::from("/plugins/zeta"),
    );
    mgr.load_plugin(
        manifest_with_field(
            "alpha",
            "agents",
            serde_json::json!({
                "zebra": {"system_prompt": "z"},
                "browser": {"prompt": "b"},
            }),
        ),
        PathBuf::from("/plugins/alpha"),
    );

    let agents = mgr.plugin_agents();
    let names: Vec<&str> = agents.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, vec!["browser", "zebra", "aardvark"]);
    assert_eq!(agents[0].1, serde_json::json!({"prompt": "b"}));
    // An array entry is returned as written, including its `name`.
    assert_eq!(
        agents[2].1,
        serde_json::json!({"name": "aardvark", "system_prompt": "a"})
    );
}

/// A malformed `agents` document or entry is skipped with a warning, and
/// does not take the valid definitions with it.
#[test]
fn malformed_plugin_agents_are_skipped_with_a_warning() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        manifest_with_field(
            "alpha",
            "agents",
            serde_json::json!({
                "": {"system_prompt": "empty"},
                "not-object": "string",
                "good": {"system_prompt": "ok"},
            }),
        ),
        PathBuf::from("/plugins/alpha"),
    );
    mgr.load_plugin(
        manifest_with_field(
            "beta",
            "agents",
            serde_json::json!([
                {"system_prompt": "anonymous"},
                "not an object",
                {"name": "array-good", "system_prompt": "ok"},
            ]),
        ),
        PathBuf::from("/plugins/beta"),
    );
    mgr.load_plugin(
        manifest_with_field("gamma", "agents", serde_json::json!("not agents")),
        PathBuf::from("/plugins/gamma"),
    );

    let log = WarningLog::default();
    let agents = tracing::subscriber::with_default(log.clone(), || mgr.plugin_agents());
    let names: Vec<&str> = agents.iter().map(|(name, _)| name.as_str()).collect();
    // Plugins contribute in name order: alpha before beta.
    assert_eq!(names, vec!["good", "array-good"]);

    let warnings = log.warnings();
    assert_eq!(warnings.len(), 5, "{warnings:?}");
    for plugin in ["alpha", "beta", "gamma"] {
        assert!(
            warnings.iter().any(|warning| warning.contains(plugin)),
            "no warning named {plugin}: {warnings:?}"
        );
    }
}

/// Servers merge deterministically, and a duplicate name is refused rather
/// than letting a later plugin silently replace the earlier definition.
#[test]
fn plugin_mcp_servers_merges_in_name_order_and_refuses_duplicates() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        manifest_with_field(
            "zeta",
            "mcpServers",
            serde_json::json!({
                "shared": {"command": "zeta"},
                "zeta-only": {"command": "z"},
            }),
        ),
        PathBuf::from("/plugins/zeta"),
    );
    mgr.load_plugin(
        manifest_with_field(
            "alpha",
            "mcpServers",
            serde_json::json!({
                "alpha-only": {"command": "a"},
                "shared": {"command": "alpha"},
            }),
        ),
        PathBuf::from("/plugins/alpha"),
    );

    let log = WarningLog::default();
    let merged = tracing::subscriber::with_default(log.clone(), || mgr.plugin_mcp_servers())
        .expect("servers from both plugins are collected");
    assert_eq!(
        merged,
        serde_json::json!({
            "mcpServers": {
                "alpha-only": {"command": "a"},
                "shared": {"command": "alpha"},
                "zeta-only": {"command": "z"},
            }
        })
    );

    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("shared"), "{warnings:?}");
    assert!(warnings[0].contains("zeta"), "{warnings:?}");
}

/// A malformed MCP document or entry is skipped with a warning; the other
/// plugins' servers still merge.
#[test]
fn malformed_plugin_mcp_servers_are_skipped_with_a_warning() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        manifest_with_field(
            "alpha",
            "mcpServers",
            serde_json::json!({
                "string-config": "not an object",
                "ok": {"command": "a"},
            }),
        ),
        PathBuf::from("/plugins/alpha"),
    );
    mgr.load_plugin(
        manifest_with_field("beta", "mcpServers", serde_json::json!("not servers")),
        PathBuf::from("/plugins/beta"),
    );

    let log = WarningLog::default();
    let merged = tracing::subscriber::with_default(log.clone(), || mgr.plugin_mcp_servers())
        .expect("the valid server still contributes");
    assert_eq!(
        merged,
        serde_json::json!({"mcpServers": {"ok": {"command": "a"}}})
    );
    assert_eq!(log.warnings().len(), 2, "{:?}", log.warnings());
}

/// Inactive plugins contribute neither agents nor MCP servers.
#[test]
fn inactive_plugins_contribute_no_agents_or_mcp_servers() {
    let mgr = PluginManager::new();
    let manifest = manifest_with_field(
        "inactive",
        "agents",
        serde_json::json!({"reviewer": {"system_prompt": "r"}}),
    );
    let mut manifest = manifest;
    manifest.mcp_servers = Some(serde_json::json!({"server": {"command": "s"}}));
    mgr.load_plugin(manifest, PathBuf::from("/plugins/inactive"));
    assert!(mgr.unload_plugin("inactive"));

    assert_eq!(mgr.plugin_agents(), Vec::new());
    assert!(mgr.plugin_mcp_servers().is_none());
}

/// Every documented component is now a real source, so nothing is
/// reported as accepted-but-unimplemented.
#[test]
fn implemented_fields_are_no_longer_reported_as_unimplemented() {
    let manifest = manifest_with_hooks("hooked", &serde_json::json!([]));
    assert_eq!(manifest.unimplemented_fields(), Vec::<&str>::new());

    let all_fields: PluginManifest = serde_json::from_str(
        r#"{"name":"n","hooks":[],"agents":{},"mcpServers":{},"outputStyles":{},
            "themes":{},"workflows":{},"monitors":{},"lspServers":{},"channels":{},
            "binaries":{},"types":{},"settings":{},"experimental":true}"#,
    )
    .unwrap();
    assert!(
        all_fields.unimplemented_fields().is_empty(),
        "{:?}",
        all_fields.unimplemented_fields()
    );
}

// ── plugin component sources ─────────────────────────────────────────

/// Load a manifest for `name` with `field` set, rooted at `dir`.
fn load_component(
    mgr: &PluginManager,
    dir: &Path,
    name: &str,
    field: &str,
    value: serde_json::Value,
) {
    // The directory does not have to exist: tests that exercise path
    // resolution create their files explicitly.
    mgr.load_plugin(manifest_with_field(name, field, value), dir.join(name));
}

#[test]
fn plugin_settings_merge_first_wins_and_warn_duplicates() {
    let mgr = PluginManager::new();
    // Loaded out of order on purpose: plugin-name order decides.
    load_component(
        &mgr,
        Path::new("/plugins"),
        "zeta",
        "settings",
        serde_json::json!({"theme": "dark", "zeta-only": 1}),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "alpha",
        "settings",
        serde_json::json!({"theme": "light", "alpha-only": true}),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "broken",
        "settings",
        serde_json::json!("not settings"),
    );

    let log = WarningLog::default();
    let merged = tracing::subscriber::with_default(log.clone(), || mgr.plugin_settings())
        .expect("the valid settings fragments merge");

    assert_eq!(
        merged,
        serde_json::json!({
            "alpha-only": true,
            "theme": "light",
            "zeta-only": 1,
        }),
        "alpha sorts first, so its `theme` wins"
    );
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("theme") && warning.contains("zeta")),
        "no duplicate warning for `theme`: {warnings:?}"
    );
    assert!(
        warnings.iter().any(|warning| warning.contains("broken")),
        "no warning for malformed settings: {warnings:?}"
    );
}

#[test]
fn plugin_output_styles_accept_maps_arrays_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    load_component(
        &mgr,
        dir.path(),
        "alpha",
        "outputStyles",
        serde_json::json!({"mapped": {"foreground": "red"}}),
    );
    load_component(
        &mgr,
        dir.path(),
        "beta",
        "outputStyles",
        serde_json::json!([{"name": "listed", "foreground": "blue"}]),
    );
    // A path is read against the plugin directory.
    let gamma = dir.path().join("gamma");
    std::fs::create_dir_all(gamma.join("styles")).unwrap();
    std::fs::write(
        gamma.join("styles/from-file.json"),
        r#"{"foreground":"green"}"#,
    )
    .unwrap();
    mgr.load_plugin(
        manifest_with_field(
            "gamma",
            "outputStyles",
            serde_json::json!("styles/from-file.json"),
        ),
        gamma,
    );

    let styles = mgr.plugin_output_styles().expect("styles contribute");
    assert_eq!(
        styles,
        serde_json::json!({
            "from-file": {"foreground": "green"},
            "listed": {"name": "listed", "foreground": "blue"},
            "mapped": {"foreground": "red"},
        })
    );
}

/// A later plugin cannot silently replace a name an earlier plugin
/// declared: component names merge in plugin-name order, first wins.
#[test]
fn named_components_refuse_duplicates_in_plugin_name_order() {
    let mgr = PluginManager::new();
    load_component(
        &mgr,
        Path::new("/plugins"),
        "zeta",
        "outputStyles",
        serde_json::json!({"shared": {"from": "zeta"}}),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "alpha",
        "outputStyles",
        serde_json::json!({"shared": {"from": "alpha"}}),
    );

    let log = WarningLog::default();
    let styles = tracing::subscriber::with_default(log.clone(), || mgr.plugin_output_styles())
        .expect("the first declaration contributes");
    assert_eq!(styles, serde_json::json!({"shared": {"from": "alpha"}}));
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("zeta") && warnings[0].contains("shared"),
        "{warnings:?}"
    );
}

#[test]
fn plugin_themes_resolve_paths_and_reject_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();

    // Object and array shapes.
    load_component(
        &mgr,
        dir.path(),
        "mapped",
        "themes",
        serde_json::json!({"mapped": {"background": "#fff"}}),
    );
    load_component(
        &mgr,
        dir.path(),
        "listed",
        "themes",
        serde_json::json!([{"name": "listed", "background": "#eee"}]),
    );

    // A top-level path resolves against the plugin directory.
    let path_plugin = dir.path().join("path-themes");
    std::fs::create_dir_all(path_plugin.join("themes")).unwrap();
    std::fs::write(
        path_plugin.join("themes/dark.json"),
        r##"{"background":"#000"}"##,
    )
    .unwrap();
    mgr.load_plugin(
        manifest_with_field(
            "path-themes",
            "themes",
            serde_json::json!("themes/dark.json"),
        ),
        path_plugin,
    );

    let escape = dir.path().join("escape");
    std::fs::create_dir_all(&escape).unwrap();
    mgr.load_plugin(
        manifest_with_field("escape", "themes", serde_json::json!("../outside.json")),
        escape,
    );
    let absolute = dir.path().join("absolute");
    std::fs::create_dir_all(&absolute).unwrap();
    mgr.load_plugin(
        manifest_with_field("absolute", "themes", serde_json::json!("/etc/passwd")),
        absolute,
    );

    let log = WarningLog::default();
    let themes = tracing::subscriber::with_default(log.clone(), || mgr.plugin_themes())
        .expect("the valid themes contribute");

    assert_eq!(
        themes,
        serde_json::json!({
            "dark": {"background": "#000"},
            "listed": {"name": "listed", "background": "#eee"},
            "mapped": {"background": "#fff"},
        })
    );
    let warnings = log.warnings();
    assert!(
        warnings.iter().any(|warning| warning.contains("escape")),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|warning| warning.contains("absolute")),
        "{warnings:?}"
    );
}

#[test]
fn plugin_workflows_resolve_scripts_and_keep_inline_values() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("flows");
    std::fs::create_dir_all(plugin.join("workflows")).unwrap();
    std::fs::write(plugin.join("workflows/deploy.js"), "console.log('deploy');").unwrap();

    // A map with an inline value and a path value.
    let mgr2 = PluginManager::new();
    mgr2.load_plugin(
        manifest_with_field(
            "flows",
            "workflows",
            serde_json::json!({
                "inline": "console.log('inline');",
                "script": "workflows/deploy.js",
            }),
        ),
        plugin,
    );
    // An array entry keeps the entry as written.
    mgr2.load_plugin(
        manifest_with_field(
            "other",
            "workflows",
            serde_json::json!([{"name": "listed-flow", "script": "x"}]),
        ),
        dir.path().join("other"),
    );

    let flows = mgr2.plugin_workflows().expect("workflows contribute");
    assert_eq!(
        flows,
        serde_json::json!({
            "inline": "console.log('inline');",
            "listed-flow": {"name": "listed-flow", "script": "x"},
            "script": {
                "path": "workflows/deploy.js",
                "script": "console.log('deploy');",
            },
        })
    );
}

#[test]
fn plugin_monitors_read_paths_and_the_default_file() {
    let dir = tempfile::tempdir().unwrap();

    let path_plugin = dir.path().join("path-monitor");
    std::fs::create_dir_all(path_plugin.join("monitors")).unwrap();
    std::fs::write(
        path_plugin.join("monitors/watch.js"),
        "setInterval(() => {}, 1000);",
    )
    .unwrap();
    let mgr = PluginManager::new();
    mgr.load_plugin(
        manifest_with_field(
            "path-monitor",
            "monitors",
            serde_json::json!("monitors/watch.js"),
        ),
        path_plugin,
    );

    // Omitting `monitors` falls back to the reference default file.
    let default_plugin = dir.path().join("default-monitor");
    std::fs::create_dir_all(default_plugin.join("monitors")).unwrap();
    std::fs::write(
        default_plugin.join("monitors/monitors.json"),
        r#"{"default-monitor":{"script":"watch.js"}}"#,
    )
    .unwrap();
    mgr.load_plugin(
        manifest_with_field("default-monitor", "hooks", serde_json::json!([])),
        default_plugin,
    );

    let monitors = mgr.plugin_monitors().expect("monitors contribute");
    assert_eq!(
        monitors,
        serde_json::json!({
            "default-monitor": {"script": "watch.js"},
            "watch": "setInterval(() => {}, 1000);",
        })
    );
}

#[test]
fn plugin_lsp_servers_accept_maps_arrays_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();

    load_component(
        &mgr,
        dir.path(),
        "alpha",
        "lspServers",
        serde_json::json!({"rust": {"command": "rust-analyzer"}}),
    );
    load_component(
        &mgr,
        dir.path(),
        "beta",
        "lspServers",
        serde_json::json!([{"name": "typescript", "command": "tsserver"}]),
    );

    let path_plugin = dir.path().join("gamma");
    std::fs::create_dir_all(path_plugin.join("lsp")).unwrap();
    std::fs::write(
        path_plugin.join("lsp/python.lsp.json"),
        r#"{"command":"pylsp"}"#,
    )
    .unwrap();
    mgr.load_plugin(
        manifest_with_field(
            "gamma",
            "lspServers",
            serde_json::json!("lsp/python.lsp.json"),
        ),
        path_plugin,
    );

    let servers = mgr.plugin_lsp_servers().expect("servers contribute");
    assert_eq!(
        servers,
        serde_json::json!({
            "gamma": {"command": "pylsp"},
            "rust": {"command": "rust-analyzer"},
            "typescript": {"name": "typescript", "command": "tsserver"},
        })
    );
}

#[test]
fn plugin_channels_require_a_server_and_keep_entries_as_written() {
    let mgr = PluginManager::new();
    load_component(
        &mgr,
        Path::new("/plugins"),
        "alpha",
        "channels",
        serde_json::json!([
            {"server": "slack", "displayName": "Slack", "userConfig": {"a": 1}},
            {"displayName": "missing server"},
        ]),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "beta",
        "channels",
        serde_json::json!({"chat": {"server": "discord", "displayName": "Discord"}}),
    );

    let log = WarningLog::default();
    let channels = tracing::subscriber::with_default(log.clone(), || mgr.plugin_channels())
        .expect("the valid channels contribute");
    assert_eq!(
        channels,
        serde_json::json!({
            "chat": {"server": "discord", "displayName": "Discord"},
            "slack": {
                "server": "slack",
                "displayName": "Slack",
                "userConfig": {"a": 1},
            },
        })
    );
    assert_eq!(log.warnings().len(), 1, "{:?}", log.warnings());
}

/// A delivery target is accepted only where it can be trusted: https
/// anywhere, plain http on loopback, and a tool delivery to another server.
#[test]
fn channel_delivery_is_validated() {
    let ok = |entry: serde_json::Value| ChannelDelivery::parse(&entry, "source").unwrap();
    assert_eq!(
        ChannelDelivery::parse(&serde_json::json!({"server": "source"}), "source").unwrap(),
        None
    );
    assert_eq!(
        ok(serde_json::json!({"deliver": {"url": "https://hooks.example.com/x"}})),
        Some(ChannelDelivery::Webhook {
            url: "https://hooks.example.com/x".into()
        })
    );
    assert_eq!(
        ok(serde_json::json!({"deliver": {"url": "http://127.0.0.1:8080/x"}})),
        Some(ChannelDelivery::Webhook {
            url: "http://127.0.0.1:8080/x".into()
        })
    );
    // A tool delivery names a different server and one of its tools.
    assert_eq!(
        ok(serde_json::json!({"deliver": {"server": "pager", "tool": "raise"}})),
        Some(ChannelDelivery::McpTool {
            server: "pager".into(),
            tool: "raise".into()
        })
    );
    // A command delivery runs an absolute program with its arguments.
    let notify = std::env::temp_dir().join("notify");
    assert_eq!(
        ok(serde_json::json!({"deliver": {"command": notify.to_string_lossy()}})),
        Some(ChannelDelivery::Command {
            command: notify.to_string_lossy().into_owned(),
            args: Vec::new()
        })
    );
    assert_eq!(
        ok(serde_json::json!({
            "deliver": {"command": notify.to_string_lossy(), "args": ["--ops", "now"]}
        })),
        Some(ChannelDelivery::Command {
            command: notify.to_string_lossy().into_owned(),
            args: vec!["--ops".into(), "now".into()]
        })
    );
    assert_eq!(
        ok(serde_json::json!({"deliver": {"command": notify.to_string_lossy(), "args": []}})),
        Some(ChannelDelivery::Command {
            command: notify.to_string_lossy().into_owned(),
            args: Vec::new()
        })
    );

    for (entry, needle) in [
        (
            serde_json::json!({"deliver": {"url": "http://hooks.example.com/x"}}),
            "plain http",
        ),
        (
            serde_json::json!({"deliver": {"url": "ftp://example.com/x"}}),
            "scheme",
        ),
        (serde_json::json!({"deliver": {"url": "  "}}), "empty"),
        (
            serde_json::json!({"deliver": {"url": "not a url"}}),
            "not a URL",
        ),
        // A tool delivery aimed at the channel's own server would feed the
        // notifications that produced the event.
        (
            serde_json::json!({"deliver": {"server": "source", "tool": "x"}}),
            "own server",
        ),
        (serde_json::json!({"deliver": {"server": "pager"}}), "tool"),
        (serde_json::json!({"deliver": {"tool": "raise"}}), "server"),
        (
            serde_json::json!({"deliver": {"server": "  ", "tool": "raise"}}),
            "empty",
        ),
        // A command must be an absolute path, so a `PATH` lookup cannot
        // redirect what the manifest said.
        (
            serde_json::json!({"deliver": {"command": "notify.sh"}}),
            "absolute path",
        ),
        (serde_json::json!({"deliver": {"command": "  "}}), "empty"),
        (
            serde_json::json!({"deliver": {"command": 7}}),
            "`command` string",
        ),
        (
            serde_json::json!({"deliver": {"command": notify.to_string_lossy(), "args": ["a", 7]}}),
            "args must be strings",
        ),
        (
            serde_json::json!({"deliver": {"command": notify.to_string_lossy(), "args": "--ops"}}),
            "args must be an array",
        ),
        // Two transports in one object are ambiguous, not one-plus-extra.
        (
            serde_json::json!({"deliver": {"url": "https://hooks.example.com/x", "command": "/bin/notify"}}),
            "more than one transport",
        ),
        (
            serde_json::json!({"deliver": {"server": "pager", "tool": "raise", "command": "/bin/notify"}}),
            "more than one transport",
        ),
        (serde_json::json!({"deliver": {}}), "one of"),
    ] {
        let error = ChannelDelivery::parse(&entry, "source").expect_err("should be refused");
        assert!(error.contains(needle), "{error:?} for {entry}");
    }
}

/// A refused delivery is reported, not dropped: the channel is listed as
/// `DeliveryInvalid` with the reason, and nothing subscribes a webhook.
#[test]
fn a_refused_delivery_is_reported_on_the_channel() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [{"server": "chat", "deliver": {"url": "http://remote.example.com/x"}}]
        }))
        .unwrap(),
        std::path::PathBuf::from("/tmp/chan"),
    );
    let report = mgr.plugin_channel_report();
    assert_eq!(report[0].status, ChannelStatus::DeliveryInvalid);
    assert!(report[0].delivery.is_none());
    assert!(
        report[0]
            .delivery_error
            .as_deref()
            .is_some_and(|error| error.contains("plain http")),
        "{report:?}"
    );
    assert!(report[0].render().contains("delivery refused"));
}

/// A valid declaration is carried on the report and shown by `render`.
#[test]
fn an_accepted_delivery_is_shown_on_the_channel() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [{"server": "chat", "deliver": {"url": "https://hooks.example.com/x"}}]
        }))
        .unwrap(),
        std::path::PathBuf::from("/tmp/chan"),
    );
    let report = mgr.plugin_channel_report();
    assert_eq!(report[0].status, ChannelStatus::Idle);
    assert_eq!(
        report[0].delivery.as_ref().map(ChannelDelivery::describe),
        Some("https://hooks.example.com/x".to_string())
    );
    assert!(
        report[0]
            .render()
            .contains("-> https://hooks.example.com/x")
    );
}

#[derive(Debug, Default)]
struct RecordingSink {
    events: std::sync::Mutex<Vec<PluginChannelEvent>>,
}

impl RecordingSink {
    fn events(&self) -> Vec<PluginChannelEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl ChannelSink for RecordingSink {
    fn deliver(&self, event: PluginChannelEvent) {
        self.events.lock().unwrap().push(event);
    }
}

#[test]
fn channel_report_distinguishes_idle_from_an_unconfigured_server() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [
                {"server": "chat", "displayName": "Team chat"},
                {"server": "missing", "displayName": "Nowhere"},
            ],
        }))
        .unwrap(),
        PathBuf::from("/plugins/chan"),
    );

    let report = mgr.plugin_channel_report();
    assert_eq!(report.len(), 2, "{report:?}");
    let chat = report
        .iter()
        .find(|entry| entry.server == "chat")
        .expect("the configured channel is reported");
    assert_eq!(chat.status, ChannelStatus::Idle);
    assert_eq!(chat.subscribers, 0);
    assert_eq!(chat.render(), "Team chat -> chat [idle (no subscriber)]");

    let missing = report
        .iter()
        .find(|entry| entry.server == "missing")
        .expect("a channel naming an unknown server is still reported");
    assert_eq!(missing.status, ChannelStatus::ServerNotConfigured);
    assert!(missing.render().contains("server not configured"));
}

#[test]
fn route_channel_notification_reaches_subscribed_sinks() {
    let mgr = PluginManager::new();
    mgr.load_plugin(
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"slack": {"command": "slack-server"}},
            "channels": [{"server": "slack", "displayName": "Slack"}],
        }))
        .unwrap(),
        PathBuf::from("/plugins/chan"),
    );

    let sink = Arc::new(RecordingSink::default());
    mgr.subscribe_channel("slack", sink.clone());

    let report = mgr.plugin_channel_report();
    let slack = report
        .iter()
        .find(|entry| entry.channel == "slack")
        .unwrap();
    assert_eq!(slack.status, ChannelStatus::Subscribed);
    assert_eq!(slack.subscribers, 1);

    let delivered = mgr.route_channel_notification(
        "slack",
        "notifications/resources/updated",
        Some(&serde_json::json!({"uri": "file:///x"})),
    );
    assert_eq!(delivered, 1);

    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].channel, "slack");
    assert_eq!(events[0].plugin, "chan");
    assert_eq!(events[0].server, "slack");
    assert_eq!(events[0].method, "notifications/resources/updated");
    assert_eq!(events[0].params.as_ref().unwrap()["uri"], "file:///x");

    // A notification from a server no channel names is not delivered, and
    // the count says so rather than pretending it went somewhere.
    assert_eq!(
        mgr.route_channel_notification("nobody", "notifications/x", None),
        0
    );

    assert_eq!(mgr.unsubscribe_channel("slack"), 1);
    assert_eq!(mgr.channel_subscribers("slack"), 0);
}

#[test]
fn plugin_type_registry_reads_declared_dts_into_memory() {
    let plugin_dir = tempfile::tempdir().unwrap();
    let plugin_root = plugin_dir.path().join("typed");
    std::fs::create_dir_all(plugin_root.join("types")).unwrap();
    std::fs::write(
        plugin_root.join("types/index.d.ts"),
        "declare module 'codape' { export const x: number }",
    )
    .unwrap();

    let mgr = PluginManager::new();
    mgr.load_plugin(
        manifest_with_field(
            "typed",
            "types",
            serde_json::json!({"main": "types/index.d.ts"}),
        ),
        plugin_root,
    );

    let registry = mgr.plugin_type_registry();
    assert!(registry.errors().is_empty(), "{:?}", registry.errors());
    let file = registry.get("main").expect("the declaration is loaded");
    assert_eq!(file.plugin, "typed");
    assert_eq!(file.path, "types/index.d.ts");
    assert_eq!(
        registry.render("main").unwrap(),
        "declare module 'codape' { export const x: number }"
    );
    assert_eq!(registry.list().len(), 1);
}

#[test]
fn plugin_type_registry_reports_an_unreadable_file_instead_of_dropping_it() {
    let mgr = PluginManager::new();
    // The declared file does not exist under the plugin directory.
    mgr.load_plugin(
        manifest_with_field("broken", "types", serde_json::json!("missing.d.ts")),
        PathBuf::from("/plugins/broken"),
    );

    let registry = mgr.plugin_type_registry();
    assert!(registry.is_empty());
    assert_eq!(registry.errors().len(), 1, "{:?}", registry.errors());
    assert_eq!(registry.errors()[0].0, "broken");
    assert!(registry.errors()[0].1.contains("missing.d.ts"));
}

#[test]
fn plugin_binaries_require_url_and_a_64_hex_sha256() {
    let valid = "a".repeat(64);
    let mgr = PluginManager::new();
    load_component(
        &mgr,
        Path::new("/plugins"),
        "alpha",
        "binaries",
        serde_json::json!({
            "good": {"url": "https://example.com/good", "sha256": valid},
            "short-hash": {"url": "https://example.com/x", "sha256": "abc"},
            "no-url": {"sha256": "b".repeat(64)},
            "not-an-object": "nope",
        }),
    );

    let log = WarningLog::default();
    let binaries = tracing::subscriber::with_default(log.clone(), || mgr.plugin_binaries())
        .expect("the valid binary contributes");
    assert_eq!(
        binaries,
        serde_json::json!({
            "good": {"url": "https://example.com/good", "sha256": valid},
        })
    );
    assert_eq!(log.warnings().len(), 3, "{:?}", log.warnings());
}

#[test]
fn export_writes_all_five_artefact_kinds() {
    let plugin_dir = tempfile::tempdir().unwrap();
    let plugin_root = plugin_dir.path().join("typed");
    std::fs::create_dir_all(plugin_root.join("types")).unwrap();
    std::fs::write(
        plugin_root.join("types/index.d.ts"),
        "declare module 'codape' { export const x: number }",
    )
    .unwrap();

    let mgr = PluginManager::new();
    mgr.load_plugin(
        manifest_with_field("typed", "types", serde_json::json!("types/index.d.ts")),
        plugin_root,
    );

    let tools = vec![
        ToolTypeSchema {
            name: "Bash".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
            }),
            output_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {"stdout": {"type": "string"}},
                "required": ["stdout"],
            })),
        },
        ToolTypeSchema {
            name: "Read".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"file_path": {"type": "string"}},
                "required": ["file_path"],
            }),
            output_schema: None,
        },
    ];

    let out = tempfile::tempdir().unwrap();
    let exported = mgr.export_plugin_types(out.path(), &tools).unwrap();
    assert_eq!(exported.len(), 5, "{exported:?}");

    let engine = out.path().join("codape/index.d.ts");
    let builtins = out.path().join("codape-tools/index.d.ts");
    let mcp = out.path().join("codape-mcp/index.d.ts");
    let plugin_file = out.path().join("typed/index.d.ts");
    let tsconfig = out.path().join("tsconfig.json");
    for path in [&engine, &builtins, &mcp, &plugin_file, &tsconfig] {
        assert!(path.is_file(), "{} was not written", path.display());
        assert!(
            exported.contains(path),
            "{} was not reported",
            path.display()
        );
    }

    let tool_declaration = std::fs::read_to_string(&builtins).unwrap();
    assert!(tool_declaration.contains("interface BuiltinToolInputs {"));
    assert!(tool_declaration.contains("command: string;"));
    assert!(tool_declaration.contains("stdout: string;"));
    assert!(tool_declaration.contains("Read: unknown;"));

    assert_eq!(
        std::fs::read_to_string(&plugin_file).unwrap(),
        "declare module 'codape' { export const x: number }"
    );

    let config: Value = serde_json::from_str(&std::fs::read_to_string(&tsconfig).unwrap())
        .expect("tsconfig is valid JSON");
    assert_eq!(
        config["include"],
        serde_json::json!(["codape", "codape-mcp", "codape-tools", "typed"])
    );
}

#[test]
fn plugin_types_validate_relative_dts_paths_and_skip_bad_plugins() {
    let mgr = PluginManager::new();
    load_component(
        &mgr,
        Path::new("/plugins"),
        "good-string",
        "types",
        serde_json::json!("types/index.d.ts"),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "good-object",
        "types",
        serde_json::json!({"main": "dist/main.d.ts"}),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "good-array",
        "types",
        serde_json::json!(["a.d.ts", "nested/b.d.ts"]),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "wrong-extension",
        "types",
        serde_json::json!("types/index.ts"),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "traversal",
        "types",
        serde_json::json!("../outside.d.ts"),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "absolute",
        "types",
        serde_json::json!("/tmp/index.d.ts"),
    );

    let log = WarningLog::default();
    let types = tracing::subscriber::with_default(log.clone(), || mgr.plugin_types())
        .expect("valid declarations contribute");
    assert_eq!(
        types,
        serde_json::json!({
            "good-array": ["a.d.ts", "nested/b.d.ts"],
            "good-object": {"main": "dist/main.d.ts"},
            "good-string": "types/index.d.ts",
        })
    );
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    for plugin in ["wrong-extension", "traversal", "absolute"] {
        assert!(
            warnings.iter().any(|warning| warning.contains(plugin)),
            "no warning named {plugin}: {warnings:?}"
        );
    }
}

#[test]
fn plugin_experimental_exposes_raw_values_keyed_by_plugin() {
    let mgr = PluginManager::new();
    load_component(
        &mgr,
        Path::new("/plugins"),
        "zeta",
        "experimental",
        serde_json::json!(true),
    );
    load_component(
        &mgr,
        Path::new("/plugins"),
        "alpha",
        "experimental",
        serde_json::json!({"themes": true, "evals": ["one"]}),
    );

    assert_eq!(
        mgr.plugin_experimental().unwrap(),
        serde_json::json!({
            "alpha": {"themes": true, "evals": ["one"]},
            "zeta": true,
        })
    );
}

#[test]
fn inactive_plugins_contribute_no_component_sources() {
    let mgr = PluginManager::new();
    let manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "name": "inactive",
        "outputStyles": {"style": {}},
        "themes": {"theme": {}},
        "workflows": {"flow": "x"},
        "monitors": {"monitor": "x"},
        "lspServers": {"lsp": {"command": "x"}},
        "channels": [{"server": "slack"}],
        "binaries": {"bin": {"url": "https://example.com/b", "sha256": "a".repeat(64)}},
        "types": "index.d.ts",
        "settings": {"key": true},
        "experimental": {"themes": true},
    }))
    .unwrap();
    mgr.load_plugin(manifest, PathBuf::from("/plugins/inactive"));
    assert!(mgr.unload_plugin("inactive"));

    assert!(mgr.plugin_settings().is_none());
    assert!(mgr.plugin_output_styles().is_none());
    assert!(mgr.plugin_themes().is_none());
    assert!(mgr.plugin_workflows().is_none());
    assert!(mgr.plugin_monitors().is_none());
    assert!(mgr.plugin_lsp_servers().is_none());
    assert!(mgr.plugin_channels().is_none());
    assert!(mgr.plugin_binaries().is_none());
    assert!(mgr.plugin_types().is_none());
    assert!(mgr.plugin_experimental().is_none());
}

/// Serve one canned HTTP response on a loopback port and return its URL.
async fn serve_once(response: Vec<u8>) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request).await;
        let _ = socket.write_all(&response).await;
        let _ = socket.shutdown().await;
    });
    format!("http://{address}/binary")
}

fn http_response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn plugin_with_binary(dir: &Path, url: &str, sha256: &str) -> PluginManager {
    let mgr = PluginManager::new();
    let plugin_dir = dir.join("fetcher");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    mgr.load_plugin(
        manifest_with_field(
            "fetcher",
            "binaries",
            serde_json::json!({"tool": {"url": url, "sha256": sha256}}),
        ),
        plugin_dir,
    );
    mgr
}

#[tokio::test]
async fn fetch_plugin_binaries_downloads_and_verifies() {
    let body = b"#!/bin/sh\necho hello\n";
    let url = serve_once(http_response("200 OK", "", body)).await;
    let dir = tempfile::tempdir().unwrap();
    let mgr = plugin_with_binary(dir.path(), &url, &sha256_hex(body));

    let paths = mgr.fetch_plugin_binaries("fetcher").await.unwrap();
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0], dir.path().join("fetcher/bin/tool"));
    assert_eq!(std::fs::read(&paths[0]).unwrap(), body);
}

#[tokio::test]
async fn fetch_plugin_binaries_rejects_a_bad_hash_before_writing() {
    let body = b"payload";
    let url = serve_once(http_response("200 OK", "", body)).await;
    let dir = tempfile::tempdir().unwrap();
    let mgr = plugin_with_binary(dir.path(), &url, &"0".repeat(64));

    let err = mgr.fetch_plugin_binaries("fetcher").await.unwrap_err();
    assert!(err.contains("SHA-256"), "{err}");
    assert!(!dir.path().join("fetcher/bin/tool").exists());
}

#[tokio::test]
async fn fetch_plugin_binaries_refuses_redirects() {
    let url = serve_once(http_response(
        "302 Found",
        "Location: http://127.0.0.1:1/elsewhere\r\n",
        b"",
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mgr = plugin_with_binary(dir.path(), &url, &"a".repeat(64));

    let err = mgr.fetch_plugin_binaries("fetcher").await.unwrap_err();
    assert!(err.contains("redirect"), "{err}");
}

#[tokio::test]
async fn fetch_plugin_binaries_refuses_non_https_remote_urls() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = plugin_with_binary(dir.path(), "http://example.com/tool", &"a".repeat(64));

    let err = mgr.fetch_plugin_binaries("fetcher").await.unwrap_err();
    assert!(err.contains("non-HTTPS"), "{err}");
}

#[tokio::test]
async fn fetch_plugin_binaries_enforces_the_size_limit() {
    let url = serve_once(
        b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\nConnection: close\r\n\r\n".to_vec(),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mgr = plugin_with_binary(dir.path(), &url, &"a".repeat(64));

    let err = mgr.fetch_plugin_binaries("fetcher").await.unwrap_err();
    assert!(err.contains("larger than"), "{err}");
}

// ── userConfig injection ─────────────────────────────────────────────

fn manifest_with_options() -> PluginManifest {
    serde_json::from_str(
        r#"{
            "name": "configured",
            "entrypoint": "bin/plugin --region ${user_config.REGION}",
            "env": {"ENDPOINT": "https://${user_config.REGION}.example.com"},
            "userConfig": {
                "TOKEN": {"type": "string", "required": true},
                "REGION": {"type": "string", "default": "eu"}
            }
        }"#,
    )
    .unwrap()
}

#[test]
fn user_config_becomes_plugin_option_variables() {
    let manifest = manifest_with_options();
    let values = manifest
        .resolve_options(&HashMap::new(), |key| {
            (key == "CODAPE_PLUGIN_OPTION_TOKEN").then(|| "from-env".to_string())
        })
        .unwrap();

    assert_eq!(values["TOKEN"], "from-env");
    assert_eq!(values["REGION"], "eu");

    let env = manifest.build_env(&values);
    assert_eq!(env["CODAPE_PLUGIN_OPTION_TOKEN"], "from-env");
    assert_eq!(env["CODAPE_PLUGIN_OPTION_REGION"], "eu");
    assert_eq!(env["ENDPOINT"], "https://eu.example.com");
}

#[test]
fn user_config_substitution_fills_the_entrypoint() {
    let manifest = manifest_with_options();
    let values = manifest
        .resolve_options(&HashMap::new(), |key| {
            (key == "CODAPE_PLUGIN_OPTION_TOKEN").then(|| "value".to_string())
        })
        .unwrap();
    let entrypoint =
        substitute_user_config(manifest.entrypoint.as_deref().unwrap_or_default(), &values);
    assert_eq!(entrypoint, "bin/plugin --region eu");
}

#[test]
fn a_value_supplied_by_the_host_beats_the_environment() {
    let manifest = manifest_with_options();
    let provided = HashMap::from([("TOKEN".to_string(), "from-host".to_string())]);
    let values = manifest
        .resolve_options(&provided, |_| Some("from-env".into()))
        .unwrap();
    assert_eq!(values["TOKEN"], "from-host");
}

#[test]
fn a_sensitive_option_may_not_have_a_plaintext_default() {
    let manifest: PluginManifest = serde_json::from_str(
        r#"{"name":"n","userConfig":{"API_KEY":{"sensitive":true,"default":"hunter2"}}}"#,
    )
    .unwrap();
    let err = manifest
        .resolve_options(&HashMap::new(), |_| None)
        .unwrap_err();
    assert!(err.contains("plaintext default"), "{err}");
}

#[test]
fn an_unresolved_keyring_reference_is_refused() {
    let manifest: PluginManifest =
        serde_json::from_str(r#"{"name":"n","userConfig":{"API_KEY":{"sensitive":true}}}"#)
            .unwrap();
    let provided = HashMap::from([("API_KEY".to_string(), "keyring://codape/api".to_string())]);
    let err = manifest.resolve_options(&provided, |_| None).unwrap_err();
    assert!(err.contains("keyring://codape/api"), "{err}");
}

#[test]
fn a_required_option_with_no_value_stops_the_plugin() {
    let manifest = manifest_with_options();
    let err = manifest
        .resolve_options(&HashMap::new(), |_| None)
        .unwrap_err();
    assert!(err.contains("required"), "{err}");
    assert!(err.contains("CODAPE_PLUGIN_OPTION_TOKEN"), "{err}");
}

#[test]
fn an_optional_option_with_no_value_is_simply_absent() {
    let manifest: PluginManifest =
        serde_json::from_str(r#"{"name":"n","userConfig":{"REGION":{"type":"string"}}}"#).unwrap();
    let values = manifest.resolve_options(&HashMap::new(), |_| None).unwrap();
    assert!(values.is_empty());
    assert!(manifest.build_env(&values).is_empty());
}

#[test]
fn an_option_name_that_cannot_be_an_environment_variable_is_refused() {
    let manifest: PluginManifest =
        serde_json::from_str(r#"{"name":"n","userConfig":{"bad-key":{}}}"#).unwrap();
    let err = manifest
        .resolve_options(&HashMap::new(), |_| None)
        .unwrap_err();
    assert!(err.contains("bad-key"), "{err}");
}

#[test]
fn a_number_option_outside_its_min_max_is_refused() {
    let manifest: PluginManifest = serde_json::from_str(
        r#"{"name":"n","userConfig":{"PORT":{"type":"number","min":1024,"max":65535}}}"#,
    )
    .unwrap();

    let provided = HashMap::from([("PORT".to_string(), "80".to_string())]);
    let err = manifest.resolve_options(&provided, |_| None).unwrap_err();
    assert!(err.contains("PORT") && err.contains("minimum"), "{err}");

    let provided = HashMap::from([("PORT".to_string(), "70000".to_string())]);
    let err = manifest.resolve_options(&provided, |_| None).unwrap_err();
    assert!(err.contains("PORT") && err.contains("maximum"), "{err}");

    let provided = HashMap::from([("PORT".to_string(), "8080".to_string())]);
    let values = manifest.resolve_options(&provided, |_| None).unwrap();
    assert_eq!(values["PORT"], "8080");
}

#[test]
fn a_number_option_that_is_not_a_number_is_refused() {
    let manifest: PluginManifest =
        serde_json::from_str(r#"{"name":"n","userConfig":{"N":{"type":"number"}}}"#).unwrap();
    let provided = HashMap::from([("N".to_string(), "not-a-number".to_string())]);
    let err = manifest.resolve_options(&provided, |_| None).unwrap_err();
    assert!(err.contains('N') && err.contains("number"), "{err}");
}

#[test]
fn a_boolean_option_that_is_not_a_boolean_is_refused() {
    let manifest: PluginManifest =
        serde_json::from_str(r#"{"name":"n","userConfig":{"ON":{"type":"boolean"}}}"#).unwrap();
    let provided = HashMap::from([("ON".to_string(), "yes".to_string())]);
    let err = manifest.resolve_options(&provided, |_| None).unwrap_err();
    assert!(err.contains("ON") && err.contains("boolean"), "{err}");

    let provided = HashMap::from([("ON".to_string(), "true".to_string())]);
    let values = manifest.resolve_options(&provided, |_| None).unwrap();
    assert_eq!(values["ON"], "true");
}

#[test]
fn a_string_option_outside_its_enum_is_refused() {
    let manifest: PluginManifest = serde_json::from_str(
        r#"{"name":"n","userConfig":{"MODE":{"type":"string","options":["fast","slow"]}}}"#,
    )
    .unwrap();
    let provided = HashMap::from([("MODE".to_string(), "sideways".to_string())]);
    let err = manifest.resolve_options(&provided, |_| None).unwrap_err();
    assert!(
        err.contains("MODE") && err.contains("fast, slow"),
        "the error names the key and the allowed values: {err}"
    );

    let provided = HashMap::from([("MODE".to_string(), "fast".to_string())]);
    assert!(manifest.resolve_options(&provided, |_| None).is_ok());
}

#[test]
fn a_default_value_is_held_to_the_same_schema_as_a_supplied_one() {
    // The default is what a user who supplies nothing gets, so it must fit
    // the declaration too; otherwise the plugin receives a value the
    // manifest itself forbids.
    let manifest: PluginManifest = serde_json::from_str(
        r#"{"name":"n","userConfig":{"N":{"type":"number","min":10,"default":1}}}"#,
    )
    .unwrap();
    let err = manifest
        .resolve_options(&HashMap::new(), |_| None)
        .unwrap_err();
    assert!(err.contains('N') && err.contains("minimum"), "{err}");
}

/// WASM plugins resolve `userConfig` through the same code path as process
/// plugins. A missing required option therefore fails the spawn *before*
/// the module is loaded, even though a WASM module has no environment to
/// fall back to.
#[tokio::test]
async fn wasm_plugin_required_user_config_is_enforced_before_load() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_json = r#"{
        "name": "wasm-config",
        "runtime": "wasm",
        "entrypoint": "plugin.wasm",
        "userConfig": {"TOKEN": {"type": "string", "required": true}}
    }"#;
    std::fs::write(dir.path().join("plugin.json"), manifest_json).unwrap();
    let manifest: PluginManifest = serde_json::from_str(manifest_json).unwrap();

    let mgr = PluginManager::new();
    mgr.load_plugin(manifest, dir.path().to_path_buf());

    let err = mgr
        .spawn_plugin("wasm-config")
        .await
        .expect_err("a required option with no value must stop a WASM spawn");
    assert!(err.contains("userConfig"), "{err}");
    assert!(err.contains("TOKEN"), "{err}");
}

/// The environment really reaches the child process: a plugin script that
/// dumps its environment and answers JSON-RPC.
#[tokio::test]
async fn user_config_reaches_the_plugin_process() {
    let dir = tempfile::tempdir().unwrap();
    let dumped = dir.path().join("env.txt");
    let script = dir.path().join("plugin.sh");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
env > {dumped}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{{"jsonrpc":"2.0","id":%s,"result":[]}}\n' "$id"
done
"#,
            dumped = dumped.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let manifest_json = format!(
        r#"{{"name":"env-plugin","entrypoint":"{}","userConfig":{{"TOKEN":{{"required":true}}}}}}"#,
        script.display()
    );
    std::fs::write(dir.path().join("plugin.json"), &manifest_json).unwrap();
    let manifest: PluginManifest = serde_json::from_str(&manifest_json).unwrap();

    let mgr = PluginManager::new();
    mgr.set_plugin_option("env-plugin", "TOKEN", "s3cret");
    mgr.load_plugin(manifest, dir.path().to_path_buf());

    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        mgr.spawn_plugin("env-plugin"),
    )
    .await
    .expect("spawning the plugin timed out")
    .expect("plugin should spawn");

    let environment = std::fs::read_to_string(&dumped).unwrap();
    assert!(
        environment.contains("CODAPE_PLUGIN_OPTION_TOKEN=s3cret"),
        "the option never reached the child: {environment}"
    );
}

// ── marketplace sources ──────────────────────────────────────────────

#[test]
fn source_detection_picks_the_right_kind() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        PluginSource::detect(&dir.path().to_string_lossy()),
        PluginSource::LocalDir(_)
    ));
    for git in [
        "https://github.com/acme/plugin.git",
        "https://github.com/acme/plugin",
        "git@github.com:acme/plugin.git",
        "ssh://git@example.com/acme/plugin.git",
    ] {
        assert!(
            matches!(PluginSource::detect(git), PluginSource::Git { .. }),
            "{git} should be a git source"
        );
    }
    assert!(matches!(
        PluginSource::detect("https://example.com/plugin.tar.gz"),
        PluginSource::Archive { .. }
    ));
    assert_eq!(
        PluginSource::detect("some-plugin"),
        PluginSource::Marketplace {
            name: "some-plugin".into()
        }
    );
}

#[test]
fn a_git_transport_that_runs_commands_is_refused() {
    let err = validate_git_url("ext::sh -c 'touch /tmp/pwned'").unwrap_err();
    // The transport is what has to be named: falling through to the scheme
    // allowlist would also reject it, but for the wrong reason.
    assert!(err.contains("ext:: transport"), "{err}");
    assert!(validate_git_url("https://github.com/acme/plugin.git").is_ok());
    assert!(validate_git_url("git@github.com:acme/plugin.git").is_ok());
    assert!(validate_git_url("http://example.com/plugin.git").is_err());
}

#[tokio::test]
async fn a_non_https_archive_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let err = mgr
        .install_archive("http://example.com/plugin.tar.gz", None, dir.path())
        .await
        .unwrap_err();
    assert!(err.contains("non-HTTPS"), "{err}");
}

#[tokio::test]
async fn a_marketplace_listing_is_not_installed_as_a_source() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let err = mgr
        .install_from_source(
            &PluginSource::Marketplace {
                name: "thing".into(),
            },
            dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("marketplace listing"), "{err}");
}

// ── installing from a directory ──────────────────────────────────────

fn write_local_plugin(dir: &Path, name: &str) {
    std::fs::write(
        dir.join("plugin.json"),
        format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
    )
    .unwrap();
}

#[tokio::test]
async fn installing_from_a_local_directory_copies_it_into_place() {
    let source = tempfile::tempdir().unwrap();
    write_local_plugin(source.path(), "local-plugin");
    let install_dir = tempfile::tempdir().unwrap();

    let mgr = PluginManager::new();
    let installed = mgr
        .install_from_source(
            &PluginSource::LocalDir(source.path().to_path_buf()),
            install_dir.path(),
        )
        .await
        .unwrap();

    assert_eq!(installed, install_dir.path().join("local-plugin"));
    assert!(installed.join("plugin.json").exists());
    // The source directory is left alone: it is someone's working copy.
    assert!(source.path().join("plugin.json").exists());
    assert!(mgr.needs_refresh());
    let handle = mgr.get_plugin("local-plugin").unwrap();
    assert_eq!(handle.state, PluginState::Active);
    // A directory has no archive to sign, so nothing was verified.
    assert!(!handle.verified);
    // Nothing is left staged behind.
    assert!(!install_dir.path().join(".install-local-plugin").exists());
}

#[tokio::test]
async fn a_second_install_of_the_same_plugin_is_refused() {
    let source = tempfile::tempdir().unwrap();
    write_local_plugin(source.path(), "local-plugin");
    let install_dir = tempfile::tempdir().unwrap();

    let mgr = PluginManager::new();
    let source = PluginSource::LocalDir(source.path().to_path_buf());
    mgr.install_from_source(&source, install_dir.path())
        .await
        .unwrap();
    let err = mgr
        .install_from_source(&source, install_dir.path())
        .await
        .unwrap_err();
    assert!(err.contains("already installed"), "{err}");
}

/// What `codape plugin install <source>` does: the argument is passed
/// through as both the name and the url of a listing, and a listing whose
/// url names a directory installs from that directory.
#[tokio::test]
async fn the_cli_install_path_reaches_the_new_sources() {
    let source = tempfile::tempdir().unwrap();
    write_local_plugin(source.path(), "from-cli");
    let install_dir = tempfile::tempdir().unwrap();
    let argument = source.path().to_string_lossy().to_string();

    let mgr = PluginManager::new();
    let listing = MarketplacePlugin {
        name: argument.clone(),
        version: "latest".into(),
        url: argument,
        description: String::new(),
    };

    let installed = mgr
        .install_plugin(&listing, install_dir.path())
        .await
        .unwrap();

    assert_eq!(installed, install_dir.path().join("from-cli"));
    assert!(installed.join("plugin.json").exists());
}

#[tokio::test]
async fn installing_a_directory_without_a_manifest_fails() {
    let source = tempfile::tempdir().unwrap();
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let err = mgr
        .install_from_source(
            &PluginSource::LocalDir(source.path().to_path_buf()),
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("no plugin.json"), "{err}");
}

/// The name comes from the plugin's own manifest, so it must not be able to
/// point the install at a directory outside the install root.
#[tokio::test]
async fn a_plugin_name_that_escapes_the_install_directory_is_refused() {
    let source = tempfile::tempdir().unwrap();
    write_local_plugin(source.path(), "../../escaped");
    let install_dir = tempfile::tempdir().unwrap();
    let inside = install_dir.path().join("plugins");
    std::fs::create_dir_all(&inside).unwrap();

    let mgr = PluginManager::new();
    let err = mgr
        .install_from_source(
            &PluginSource::LocalDir(source.path().to_path_buf()),
            &inside,
        )
        .await
        .unwrap_err();

    assert!(err.contains("directory name"), "{err}");
    assert!(!install_dir.path().join("escaped").exists());
}

// ── installing from git ──────────────────────────────────────────────

/// Create a throwaway repository in a temporary directory and return its
/// path and HEAD commit.
///
/// The repository is made inside `tempfile::tempdir()`, and every command
/// is pinned with `-C`, so nothing here touches the project's own repo.
async fn run_in_repo(path: &str, args: &[&str]) -> Result<String, String> {
    let mut full: Vec<&str> = vec![
        "-C",
        path,
        "-c",
        "user.name=codape",
        "-c",
        "user.email=codape@example.invalid",
    ];
    full.extend_from_slice(args);
    run_git(&full).await
}

async fn fixture_repo(name: &str) -> Option<(tempfile::TempDir, String)> {
    if run_git(&["--version"]).await.is_err() {
        return None;
    }
    let repo = tempfile::tempdir().unwrap();
    let path = repo.path().to_string_lossy().to_string();

    run_in_repo(&path, &["init", "-q"]).await.ok()?;
    write_local_plugin(repo.path(), name);
    run_in_repo(&path, &["add", "-A"]).await.ok()?;
    run_in_repo(&path, &["commit", "-q", "-m", "plugin"])
        .await
        .ok()?;
    let commit = run_in_repo(&path, &["rev-parse", "HEAD"])
        .await
        .ok()?
        .trim()
        .to_string();
    Some((repo, commit))
}

#[tokio::test]
async fn installing_from_git_clones_the_repo_and_pins_the_commit() {
    let Some((repo, commit)) = fixture_repo("git-plugin").await else {
        eprintln!("skipping: git is not available");
        return;
    };
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();

    let installed = mgr
        .install_from_source(
            &PluginSource::Git {
                url: format!("file://{}", repo.path().display()),
                rev: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap();

    assert_eq!(installed, install_dir.path().join("git-plugin"));
    assert!(installed.join("plugin.json").exists());
    // The checkout is a snapshot, not a nested repository.
    assert!(!installed.join(".git").exists());

    let pins = PluginPinStore::load(&install_dir.path().join(PIN_FILE_NAME)).unwrap();
    assert_eq!(
        pins.get("git-plugin").unwrap().git_commit.as_deref(),
        Some(commit.as_str())
    );
}

#[tokio::test]
async fn a_git_install_that_cannot_clone_reports_why() {
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let err = mgr
        .install_from_source(
            &PluginSource::Git {
                url: "https://example.invalid/does/not/exist.git".into(),
                rev: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("git"), "{err}");
    // Nothing is left behind for the next attempt to trip over.
    assert!(
        !install_dir
            .path()
            .join(".install-https___example.invalid_does_not_exist_git")
            .exists()
    );
}

// ── github / git-subdir / unsupported sources ────────────────────────

#[test]
fn structured_source_specs_are_detected() {
    assert_eq!(
        PluginSource::detect("github:acme/plugin"),
        PluginSource::Github {
            repo: "acme/plugin".into(),
            rev: None,
            sha: None,
        }
    );
    // A branch or tag is a `rev`; a full commit is a `sha`.
    assert_eq!(
        PluginSource::detect("github:acme/plugin@main"),
        PluginSource::Github {
            repo: "acme/plugin".into(),
            rev: Some("main".into()),
            sha: None,
        }
    );
    let commit = "a".repeat(40);
    assert_eq!(
        PluginSource::detect(&format!("github:acme/plugin@{commit}")),
        PluginSource::Github {
            repo: "acme/plugin".into(),
            rev: None,
            sha: Some(commit),
        }
    );

    assert_eq!(
        PluginSource::detect("git-subdir:https://github.com/acme/mono.git#plugins/foo@v1"),
        PluginSource::GitSubdir {
            url: "https://github.com/acme/mono.git".into(),
            path: "plugins/foo".into(),
            rev: Some("v1".into()),
            sha: None,
        }
    );
    // The `@` belongs to the scp-like clone URL, not to a revision.
    assert_eq!(
        PluginSource::detect("git-subdir:git@github.com:acme/mono.git#plugins/foo"),
        PluginSource::GitSubdir {
            url: "git@github.com:acme/mono.git".into(),
            path: "plugins/foo".into(),
            rev: None,
            sha: None,
        }
    );

    // The two kinds the reference defines but Codape does not implement are
    // recognised, so they are never mistaken for a plugin name.
    assert_eq!(
        PluginSource::detect("npm:@acme/plugin"),
        PluginSource::Unsupported { kind: "npm".into() }
    );
    assert_eq!(
        PluginSource::detect("command:print-the-path"),
        PluginSource::Unsupported {
            kind: "command".into()
        }
    );
    // A bare word is still a marketplace listing, not a command.
    assert!(matches!(
        PluginSource::detect("command"),
        PluginSource::Marketplace { .. }
    ));
}

#[test]
fn github_shorthand_becomes_a_clone_url_and_the_rest_is_refused() {
    assert_eq!(
        github_clone_url("acme/plugin").unwrap(),
        "https://github.com/acme/plugin.git"
    );
    assert_eq!(
        github_clone_url("acme/my.plugin-2_x").unwrap(),
        "https://github.com/acme/my.plugin-2_x.git"
    );
    for bad in [
        "plugin",
        "acme/plugin/extra",
        "/plugin",
        "acme/",
        "../evil",
        "acme/../evil",
        "acme/pl ug in",
    ] {
        assert!(github_clone_url(bad).is_err(), "{bad} should be refused");
    }
}

#[tokio::test]
async fn a_github_source_that_is_not_owner_repo_is_refused() {
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let err = mgr
        .install_from_source(
            &PluginSource::Github {
                repo: "just-a-name".into(),
                rev: None,
                sha: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("owner/repo form"), "{err}");
}

/// A caller that asked for a commit must get that commit or an error, never
/// a branch that happens to share the name.
#[tokio::test]
async fn a_source_sha_that_is_not_a_commit_is_refused() {
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let err = mgr
        .install_from_source(
            &PluginSource::GitSubdir {
                url: "file:///nonexistent/plugin-repo".into(),
                path: "plugins/foo".into(),
                rev: None,
                sha: Some("v1".into()),
            },
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("40-character commit SHA"), "{err}");

    let err = mgr
        .install_from_source(
            &PluginSource::Github {
                repo: "acme/plugin".into(),
                rev: Some("main".into()),
                sha: Some("main".into()),
            },
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("40-character commit SHA"), "{err}");
}

/// A repository whose plugin lives in a subdirectory, so the root itself is
/// not a valid plugin.
async fn fixture_repo_with_subdir(subdir: &str, name: &str) -> Option<(tempfile::TempDir, String)> {
    if run_git(&["--version"]).await.is_err() {
        return None;
    }
    let repo = tempfile::tempdir().unwrap();
    let path = repo.path().to_string_lossy().to_string();

    run_in_repo(&path, &["init", "-q"]).await.ok()?;
    std::fs::write(repo.path().join("README.md"), "not a plugin").unwrap();
    let plugin_dir = repo.path().join(subdir);
    std::fs::create_dir_all(&plugin_dir).unwrap();
    write_local_plugin(&plugin_dir, name);
    run_in_repo(&path, &["add", "-A"]).await.ok()?;
    run_in_repo(&path, &["commit", "-q", "-m", "plugin"])
        .await
        .ok()?;
    let commit = run_in_repo(&path, &["rev-parse", "HEAD"])
        .await
        .ok()?
        .trim()
        .to_string();
    Some((repo, commit))
}

#[tokio::test]
async fn installing_from_a_git_subdirectory_installs_that_subdirectory() {
    let Some((repo, commit)) = fixture_repo_with_subdir("plugins/inner", "sub-plugin").await else {
        eprintln!("skipping: git is not available");
        return;
    };
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();

    let installed = mgr
        .install_from_source(
            &PluginSource::GitSubdir {
                url: format!("file://{}", repo.path().display()),
                path: "plugins/inner".into(),
                rev: None,
                sha: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap();

    assert_eq!(installed, install_dir.path().join("sub-plugin"));
    assert!(installed.join("plugin.json").exists());
    // Exactly the subdirectory was installed: the repository's own files did
    // not come along, and the checkout is still a snapshot.
    assert!(!installed.join("README.md").exists());
    assert!(!installed.join(".git").exists());
    // The clone and the staging directory are both gone.
    assert!(!install_dir.path().join(".install-sub-plugin").exists());
    let leftovers: Vec<_> = std::fs::read_dir(install_dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(".install-"))
        .collect();
    assert!(leftovers.is_empty(), "staging left behind: {leftovers:?}");

    // The pin is the commit the clone resolved to, exactly as a git install.
    let pins = PluginPinStore::load(&install_dir.path().join(PIN_FILE_NAME)).unwrap();
    assert_eq!(
        pins.get("sub-plugin").unwrap().git_commit.as_deref(),
        Some(commit.as_str())
    );
}

#[tokio::test]
async fn a_git_subdir_path_that_escapes_the_clone_is_refused() {
    let Some((repo, _)) = fixture_repo_with_subdir("plugins/inner", "sub-plugin").await else {
        eprintln!("skipping: git is not available");
        return;
    };
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let url = format!("file://{}", repo.path().display());

    for path in ["..", "../..", "/etc", "plugins/../../etc"] {
        let err = mgr
            .install_from_source(
                &PluginSource::GitSubdir {
                    url: url.clone(),
                    path: path.into(),
                    rev: None,
                    sha: None,
                },
                install_dir.path(),
            )
            .await
            .unwrap_err();
        assert!(
            err.contains("climbs out") || err.contains("absolute"),
            "{path}: {err}"
        );
    }

    // Nothing was installed, and no staging directory was left behind for
    // the next attempt to trip over.
    assert_eq!(mgr.list_plugins(), Vec::<String>::new());
    let leftovers: Vec<_> = std::fs::read_dir(install_dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(leftovers.is_empty(), "staging left behind: {leftovers:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_git_subdir_symlink_that_leaves_the_clone_is_refused() {
    let Some((repo, _)) = fixture_repo_with_subdir("plugins/inner", "sub-plugin").await else {
        eprintln!("skipping: git is not available");
        return;
    };
    // A committed symlink pointing outside the checkout: the path itself is
    // innocent, so only the canonicalised check catches it.
    let escape_target = repo.path().parent().unwrap().to_path_buf();
    std::os::unix::fs::symlink(&escape_target, repo.path().join("escape")).unwrap();
    let path = repo.path().to_string_lossy().to_string();
    run_in_repo(&path, &["add", "-A"]).await.unwrap();
    run_in_repo(&path, &["commit", "-q", "-m", "symlink"])
        .await
        .unwrap();

    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let err = mgr
        .install_from_source(
            &PluginSource::GitSubdir {
                url: format!("file://{}", repo.path().display()),
                path: "escape".into(),
                rev: None,
                sha: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("does not resolve inside"), "{err}");
}

#[tokio::test]
async fn a_git_subdir_path_that_does_not_exist_is_refused() {
    let Some((repo, _)) = fixture_repo_with_subdir("plugins/inner", "sub-plugin").await else {
        eprintln!("skipping: git is not available");
        return;
    };
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let err = mgr
        .install_from_source(
            &PluginSource::GitSubdir {
                url: format!("file://{}", repo.path().display()),
                path: "plugins/missing".into(),
                rev: None,
                sha: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("not a directory in the repository"), "{err}");

    // An empty path is a spec that cannot be resolved, not a root install.
    let err = mgr
        .install_from_source(
            &PluginSource::GitSubdir {
                url: format!("file://{}", repo.path().display()),
                path: String::new(),
                rev: None,
                sha: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("empty path"), "{err}");
}

/// The `command` source runs a command named by a marketplace entry. Codape
/// has no sandbox for that, so the kind is refused and nothing runs.
#[tokio::test]
async fn a_command_source_is_refused_and_never_executed() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("pwned");
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();

    let source = PluginSource::detect(&format!("command:touch {}", marker.display()));
    assert!(
        matches!(source, PluginSource::Unsupported { .. }),
        "a command spec must not become an installable source"
    );
    let err = mgr
        .install_from_source(&source, install_dir.path())
        .await
        .unwrap_err();
    assert!(err.contains("sandbox"), "{err}");
    assert!(!marker.exists(), "the command was executed");
}

#[tokio::test]
async fn the_npm_source_reports_the_reference_gap() {
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    let err = mgr
        .install_from_source(
            &PluginSource::detect("npm:@acme/plugin"),
            install_dir.path(),
        )
        .await
        .unwrap_err();
    // The reference's own message, so the gap is attributed, not invented.
    assert!(
        err.contains("NPM marketplace sources not yet implemented"),
        "{err}"
    );
}

#[test]
fn a_branch_rev_is_overridden_by_an_explicit_commit() {
    let commit = "c".repeat(40);
    assert_eq!(
        checkout_rev(Some("main"), Some(&commit)).unwrap(),
        Some(commit.as_str())
    );
    assert_eq!(checkout_rev(Some("main"), None).unwrap(), Some("main"));
    assert_eq!(checkout_rev(None, None).unwrap(), None);
}

// ── pinning ──────────────────────────────────────────────────────────

#[test]
fn sha256_matches_the_published_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    assert_eq!(
        sha256_hex(&vec![b'a'; 1_000_000]),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn a_pin_records_the_first_install_and_refuses_a_different_one() {
    let install_dir = tempfile::tempdir().unwrap();
    let first = PluginPin {
        sha256: Some("aa".repeat(32)),
        git_commit: None,
    };

    // Trust on first use: nothing is recorded, so nothing is refused.
    let store = PluginManager::check_pin(install_dir.path(), "pinned", &first).unwrap();
    assert!(store.get("pinned").is_none());
    PluginManager::record_pin(install_dir.path(), store, "pinned", &first);

    let on_disk = PluginPinStore::load(&install_dir.path().join(PIN_FILE_NAME)).unwrap();
    assert_eq!(on_disk.get("pinned"), Some(&first));

    // The same contents install again.
    assert!(PluginManager::check_pin(install_dir.path(), "pinned", &first).is_ok());

    // Different contents do not.
    let swapped = PluginPin {
        sha256: Some("bb".repeat(32)),
        git_commit: None,
    };
    let err = PluginManager::check_pin(install_dir.path(), "pinned", &swapped).unwrap_err();
    assert!(err.contains("pinned SHA-256"), "{err}");
}

#[test]
fn a_pin_file_that_cannot_be_read_is_an_error() {
    let install_dir = tempfile::tempdir().unwrap();
    std::fs::write(install_dir.path().join(PIN_FILE_NAME), "not json").unwrap();
    let pin = PluginPin {
        sha256: Some("aa".repeat(32)),
        git_commit: None,
    };
    // Forgetting the pins would turn the next install into a fresh first
    // use, which is exactly what the pin is for.
    assert!(PluginManager::check_pin(install_dir.path(), "pinned", &pin).is_err());
}

#[test]
fn a_commit_pin_is_not_checked_against_an_archive_hash() {
    let commit_pin = PluginPin {
        sha256: None,
        git_commit: Some("a".repeat(40)),
    };
    let archive = PluginPin {
        sha256: Some("b".repeat(64)),
        git_commit: None,
    };
    // The pinned fields are the ones that are checked, so a plugin pinned
    // by commit is not failed for lacking a hash it never had.
    assert!(commit_pin.check(&archive).is_err());
    assert!(archive.check(&archive).is_ok());
    assert!(PluginPin::default().check(&archive).is_ok());
}

// ── detached archive signatures ──────────────────────────────────────

/// Build a one-file `.tar.gz` plugin archive in memory.
fn plugin_archive(manifest_json: &str) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest_json.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "plugin.json", manifest_json.as_bytes())
            .unwrap();
        builder.finish().unwrap();
    }
    encoder.finish().unwrap()
}

fn test_signing_key() -> ed25519_dalek::SigningKey {
    // A deterministic test key: no RNG feature is required, and the same
    // bytes make the child-process test below reproducible.
    ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
}

fn sign_archive(key: &ed25519_dalek::SigningKey, archive: &[u8]) -> String {
    hex::encode(ed25519_dalek::Signer::sign(key, archive).to_bytes())
}

#[tokio::test]
async fn a_detached_signature_over_the_archive_installs_it() {
    let archive = plugin_archive(r#"{"name":"signed-plugin","version":"1.0.0"}"#);
    let key = test_signing_key();
    let signature = sign_archive(&key, &archive);

    let mut mgr = PluginManager::new();
    mgr.set_public_key(hex::encode(key.verifying_key().to_bytes()));
    let install_dir = tempfile::tempdir().unwrap();

    let installed = mgr
        .install_archive_bytes(&archive, Some(&signature), install_dir.path())
        .await
        .unwrap();

    assert_eq!(installed, install_dir.path().join("signed-plugin"));
    let handle = mgr.get_plugin("signed-plugin").unwrap();
    assert_eq!(handle.state, PluginState::Active);
    assert!(
        handle.verified,
        "a matching detached signature was not recorded"
    );
}

#[tokio::test]
async fn a_detached_signature_for_different_bytes_is_refused() {
    let archive = plugin_archive(r#"{"name":"signed-plugin","version":"1.0.0"}"#);
    let key = test_signing_key();
    let signature = sign_archive(&key, b"a different archive");

    let mut mgr = PluginManager::new();
    mgr.set_public_key(hex::encode(key.verifying_key().to_bytes()));
    let install_dir = tempfile::tempdir().unwrap();

    let err = mgr
        .install_archive_bytes(&archive, Some(&signature), install_dir.path())
        .await
        .unwrap_err();
    assert!(err.contains("signature verification failed"), "{err}");
    assert!(!install_dir.path().join("signed-plugin").exists());
    assert_eq!(mgr.list_plugins(), Vec::<String>::new());
}

#[tokio::test]
async fn a_missing_detached_signature_is_refused_when_a_key_is_configured() {
    let archive = plugin_archive(r#"{"name":"signed-plugin","version":"1.0.0"}"#);
    let key = test_signing_key();

    let mut mgr = PluginManager::new();
    mgr.set_public_key(hex::encode(key.verifying_key().to_bytes()));
    let install_dir = tempfile::tempdir().unwrap();

    let err = mgr
        .install_archive_bytes(&archive, None, install_dir.path())
        .await
        .unwrap_err();
    assert!(err.contains("plugin signature missing"), "{err}");
    assert!(!install_dir.path().join("signed-plugin").exists());
}

#[tokio::test]
async fn without_a_key_an_archive_still_installs_unverified() {
    let archive = plugin_archive(r#"{"name":"unsigned-plugin","version":"1.0.0"}"#);
    let mgr = PluginManager::new();
    let install_dir = tempfile::tempdir().unwrap();

    let installed = mgr
        .install_archive_bytes(&archive, None, install_dir.path())
        .await
        .unwrap();
    assert!(installed.join("plugin.json").exists());
    assert!(!mgr.get_plugin("unsigned-plugin").unwrap().verified);
}

// ── unverifiable sources with a configured key ───────────────────────

fn configure_test_key(mgr: &mut PluginManager) -> String {
    let key = test_signing_key();
    mgr.set_public_key(hex::encode(key.verifying_key().to_bytes()));
    hex::encode(key.verifying_key().to_bytes())
}

#[tokio::test]
async fn a_configured_key_refuses_an_unpinned_directory_install() {
    let source = tempfile::tempdir().unwrap();
    write_local_plugin(source.path(), "local-plugin");
    let install_dir = tempfile::tempdir().unwrap();

    let mut mgr = PluginManager::new();
    configure_test_key(&mut mgr);

    let err = mgr
        .install_from_source(
            &PluginSource::LocalDir(source.path().to_path_buf()),
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("pinned by trust-on-first-use"), "{err}");
    assert!(!install_dir.path().join("local-plugin").exists());
    assert_eq!(mgr.list_plugins(), Vec::<String>::new());
}

#[tokio::test]
async fn a_directory_pinned_by_tofu_installs_with_a_configured_key() {
    let source = tempfile::tempdir().unwrap();
    write_local_plugin(source.path(), "local-plugin");
    let install_dir = tempfile::tempdir().unwrap();

    // A previous (unkeyed) install would have recorded this pin.
    let digest = PluginManager::directory_digest(source.path()).unwrap();
    let store = PluginPinStore {
        plugins: HashMap::from([(
            "local-plugin".to_string(),
            PluginPin {
                sha256: Some(digest),
                git_commit: None,
            },
        )]),
    };
    store.save(&install_dir.path().join(PIN_FILE_NAME)).unwrap();

    let mut mgr = PluginManager::new();
    configure_test_key(&mut mgr);
    let installed = mgr
        .install_from_source(
            &PluginSource::LocalDir(source.path().to_path_buf()),
            install_dir.path(),
        )
        .await
        .unwrap();
    assert!(installed.join("plugin.json").exists());
    // Pinned, not signature-checked.
    assert!(!mgr.get_plugin("local-plugin").unwrap().verified);
}

#[tokio::test]
async fn a_configured_key_refuses_an_unpinned_git_install() {
    let Some((repo, _)) = fixture_repo("git-plugin").await else {
        eprintln!("skipping: git is not available");
        return;
    };
    let install_dir = tempfile::tempdir().unwrap();
    let mut mgr = PluginManager::new();
    configure_test_key(&mut mgr);

    let err = mgr
        .install_from_source(
            &PluginSource::Git {
                url: format!("file://{}", repo.path().display()),
                rev: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("pinned by trust-on-first-use"), "{err}");
    assert!(!install_dir.path().join("git-plugin").exists());
}

#[tokio::test]
async fn a_git_install_pinned_by_tofu_is_allowed_with_a_configured_key() {
    let Some((repo, commit)) = fixture_repo("git-plugin").await else {
        eprintln!("skipping: git is not available");
        return;
    };
    let install_dir = tempfile::tempdir().unwrap();
    let store = PluginPinStore {
        plugins: HashMap::from([(
            "git-plugin".to_string(),
            PluginPin {
                sha256: None,
                git_commit: Some(commit),
            },
        )]),
    };
    store.save(&install_dir.path().join(PIN_FILE_NAME)).unwrap();

    let mut mgr = PluginManager::new();
    configure_test_key(&mut mgr);
    let installed = mgr
        .install_from_source(
            &PluginSource::Git {
                url: format!("file://{}", repo.path().display()),
                rev: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap();
    assert!(installed.join("plugin.json").exists());
}

#[tokio::test]
async fn a_configured_key_refuses_an_unpinned_git_subdir_install() {
    let Some((repo, _)) = fixture_repo_with_subdir("plugins/inner", "sub-plugin").await else {
        eprintln!("skipping: git is not available");
        return;
    };
    let install_dir = tempfile::tempdir().unwrap();
    let mut mgr = PluginManager::new();
    configure_test_key(&mut mgr);

    let err = mgr
        .install_from_source(
            &PluginSource::GitSubdir {
                url: format!("file://{}", repo.path().display()),
                path: "plugins/inner".into(),
                rev: None,
                sha: None,
            },
            install_dir.path(),
        )
        .await
        .unwrap_err();
    assert!(err.contains("pinned by trust-on-first-use"), "{err}");
    assert!(!install_dir.path().join("sub-plugin").exists());
}

// ── retry is backed by a real spawn ──────────────────────────────────

#[tokio::test]
async fn a_spawn_failure_is_recorded_as_an_error_state() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_json = r#"{"name":"unspawnable","entrypoint":"codape-no-such-binary-9d8f"}"#;
    std::fs::write(dir.path().join("plugin.json"), manifest_json).unwrap();
    let manifest: PluginManifest = serde_json::from_str(manifest_json).unwrap();

    let mgr = PluginManager::new();
    mgr.load_plugin(manifest, dir.path().to_path_buf());

    assert!(mgr.spawn_plugin("unspawnable").await.is_err());
    let state = mgr.get_plugin("unspawnable").unwrap().state;
    assert!(
        matches!(state, PluginState::Error(_)),
        "a failed spawn left the plugin in {state:?}"
    );
}

fn write_recoverable_plugin(dir: &Path, name: &str) -> PluginManifest {
    let manifest_json = format!(r#"{{"name":"{name}","version":"1.0.0","commands":["hello"]}}"#);
    std::fs::write(dir.join("plugin.json"), &manifest_json).unwrap();
    serde_json::from_str(&manifest_json).unwrap()
}

#[test]
fn a_successful_retry_invokes_the_restart_callback() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = write_recoverable_plugin(dir.path(), "restartable");

    let mut mgr = PluginManager::new();
    mgr.load_plugin(manifest, dir.path().to_path_buf());
    mgr.set_plugin_state("restartable", PluginState::Error("broke".into()));

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let calls = Arc::clone(&calls);
        let seen = Arc::clone(&seen);
        mgr.set_restart_handler(move |name| {
            calls.fetch_add(1, Ordering::SeqCst);
            seen.lock().unwrap().push(name.to_string());
            Ok(())
        });
    }

    let outcomes = mgr.retry_failed_plugins();
    assert_eq!(
        outcomes,
        vec![RetryOutcome::Restarted("restartable".into())]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(*seen.lock().unwrap(), vec!["restartable".to_string()]);
    assert_eq!(
        mgr.get_plugin("restartable").unwrap().state,
        PluginState::Active
    );
}

#[test]
fn a_retry_without_a_restart_handler_reports_that_a_restart_is_needed() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = write_recoverable_plugin(dir.path(), "needs-spawn");

    let mgr = PluginManager::new();
    mgr.load_plugin(manifest, dir.path().to_path_buf());
    mgr.set_plugin_state("needs-spawn", PluginState::Error("broke".into()));

    let outcomes = mgr.retry_failed_plugins();
    assert_eq!(
        outcomes,
        vec![RetryOutcome::RestartRequired("needs-spawn".into())]
    );
    // Not Active: nothing has spawned it yet.
    assert_eq!(
        mgr.get_plugin("needs-spawn").unwrap().state,
        PluginState::Loading
    );
}

#[test]
fn a_retry_whose_restart_fails_stays_in_error() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = write_recoverable_plugin(dir.path(), "still-broken");

    let mut mgr = PluginManager::new();
    mgr.load_plugin(manifest, dir.path().to_path_buf());
    mgr.set_plugin_state("still-broken", PluginState::Error("broke".into()));
    mgr.set_restart_handler(|_| Err("spawn exploded".into()));

    let outcomes = mgr.retry_failed_plugins();
    assert_eq!(
        outcomes,
        vec![RetryOutcome::StillFailed("still-broken".into())]
    );
    let state = mgr.get_plugin("still-broken").unwrap().state;
    assert!(
        matches!(state, PluginState::Error(ref message) if message.contains("restart failed")),
        "{state:?}"
    );
}

// ── host-supplied userConfig from settings ───────────────────────────

#[test]
fn host_options_from_a_map_are_applied() {
    let mgr = PluginManager::new();
    let options = HashMap::from([(
        "configured".to_string(),
        HashMap::from([("TOKEN".to_string(), "from-settings".to_string())]),
    )]);
    mgr.apply_options_from_map(&options);

    assert_eq!(mgr.plugin_options("configured")["TOKEN"], "from-settings");
}

#[test]
fn options_from_settings_json_are_applied_and_stringified() {
    let mgr = PluginManager::new();
    let settings = serde_json::json!({
        "plugins": {
            "configured": {
                "options": {
                    "TOKEN": "from-settings",
                    "PORT": 8080,
                    "DEBUG": true
                }
            }
        }
    });

    assert_eq!(mgr.apply_options_from_settings(&settings).unwrap(), 3);
    let options = mgr.plugin_options("configured");
    assert_eq!(options["TOKEN"], "from-settings");
    assert_eq!(options["PORT"], "8080");
    assert_eq!(options["DEBUG"], "true");
}

#[test]
fn a_non_scalar_setting_is_an_error_not_a_silent_drop() {
    let mgr = PluginManager::new();
    let settings = serde_json::json!({
        "pluginOptions": {
            "configured": {"TOKEN": {"nested": "secret"}}
        }
    });
    let err = mgr.apply_options_from_settings(&settings).unwrap_err();
    assert!(err.contains("TOKEN"), "{err}");
}

// ── marketplace-name installs ────────────────────────────────────────

#[tokio::test]
async fn installing_by_name_without_a_marketplace_says_what_is_missing() {
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();

    let err = mgr
        .install_plugin_by_name("some-plugin", install_dir.path())
        .await
        .unwrap_err();
    assert!(err.contains("no marketplace is registered"), "{err}");
}

#[tokio::test]
async fn installing_by_name_uses_a_registered_marketplace() {
    let install_dir = tempfile::tempdir().unwrap();
    let mgr = PluginManager::new();
    // Port 1 refuses immediately; the point is that the registered
    // marketplace was the one asked, not that a download happened.
    mgr.register_marketplace("main".into(), "https://127.0.0.1:1".into())
        .unwrap();

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        mgr.install_plugin_by_name("some-plugin", install_dir.path()),
    )
    .await
    .expect("the marketplace download attempt timed out");

    let err = result.unwrap_err();
    assert!(
        err.contains("failed to download plugin 'some-plugin'"),
        "{err}"
    );
}
