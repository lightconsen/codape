use super::{ArtifactWatch, QueryEngine};
use std::io::Write as _;
use std::path::PathBuf;

#[test]
fn fires_at_half_and_ninety_percent_while_missing() {
    let dir = std::env::temp_dir().join(format!("codape-aw-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let missing = dir.join("nope.py");
    let mut watch = ArtifactWatch {
        paths: vec![missing],
        announced: [false; 2],
    };
    assert!(watch.reminder(10, 100).is_none());
    let first = watch.reminder(50, 100).expect("halfway reminder");
    assert!(first.contains("50%"), "{first}");
    assert!(first.contains("nope.py"), "{first}");
    assert!(
        watch.reminder(60, 100).is_none(),
        "fires once per milestone"
    );
    assert!(watch.reminder(90, 100).is_some());
    assert!(watch.reminder(95, 100).is_none(), "both milestones spent");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn goes_quiet_once_the_deliverable_exists() {
    let dir = std::env::temp_dir().join(format!("codape-aw2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let present = dir.join("part.FCStd");
    let mut file = std::fs::File::create(&present).unwrap();
    file.write_all(b"x").unwrap();
    let mut watch = ArtifactWatch {
        paths: vec![present],
        announced: [false; 2],
    };
    assert!(watch.reminder(90, 100).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_turn_budget_means_no_reminder() {
    let mut watch = ArtifactWatch {
        paths: vec![PathBuf::from("/definitely/missing.py")],
        announced: [false; 2],
    };
    assert!(watch.reminder(9999, 0).is_none());
}

#[test]
fn reregistering_the_same_paths_keeps_the_milestones() {
    // The artifact guard's continuation submit calls set_required_artifacts
    // again; a fresh watch would re-announce 50 % instead of advancing.
    use crate::test_utils::MockApiClient;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let checker = crate::permissions::PermissionChecker::new(
        crate::permissions::PermissionMode::BypassPermissions,
    );
    let mut engine = QueryEngine::new(
        Box::new(MockApiClient::new()),
        crate::types::ModelId::sonnet(),
        crate::state::SessionState::new(std::path::PathBuf::from("/tmp/test")),
        crate::permission_engine::PermissionEngine::new(checker),
        tx,
    );
    let paths = vec![PathBuf::from("/definitely/missing.py")];
    engine.set_required_artifacts(paths.clone());
    engine
        .artifact_watch
        .as_mut()
        .expect("watch registered")
        .announced = [true, false];
    engine.set_required_artifacts(paths);
    assert_eq!(
        engine
            .artifact_watch
            .as_ref()
            .expect("watch still registered")
            .announced,
        [true, false]
    );
    engine.set_required_artifacts(vec![PathBuf::from("/other/missing.py")]);
    assert_eq!(
        engine
            .artifact_watch
            .as_ref()
            .expect("watch still registered")
            .announced,
        [false, false],
        "a changed path list starts a fresh watch"
    );
}
