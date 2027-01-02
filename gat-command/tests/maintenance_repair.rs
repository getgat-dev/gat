//! State repair followed by a trust-state sync must not overwrite local
//! edits: a rebuilt state database carries no trusted materialization.

mod common;

use gat_core::progress::NoopProgress;
use gat_core::selection::Selection;
use std::path::PathBuf;

fn sync(repo: &gat_engine::Repository, trust_state: bool) -> gat_command::SyncOutcome {
    gat_command::sync(
        repo,
        gat_command::SyncRequest {
            selection: Selection::root().into(),
            force: false,
            dry_run: false,
            trust_state,
            fetch: false,
            repair: false,
            remote: None,
            rematerialize: false,
        },
        &NoopProgress,
    )
    .unwrap()
}

#[test]
fn repaired_state_forces_validation_before_trust_state_can_overwrite_local_edits() {
    let (tmp, repo) = common::repository();
    gat_command::init(&repo, gat_command::InitRequest::default()).unwrap();
    std::fs::write(tmp.path().join("tracked.bin"), b"original").unwrap();
    common::add_paths(&repo, &[PathBuf::from("tracked.bin")]);
    common::commit_all(tmp.path(), "add tracked.bin");
    sync(&repo, false);

    gat_engine::test_support::reset_state_database(&repo);
    assert!(matches!(
        repo.maintenance().repair_state().unwrap(),
        gat_engine::StateRepair::Rebuilt
    ));
    std::fs::write(tmp.path().join("tracked.bin"), b"locally edited").unwrap();

    let outcome = sync(&repo, true);

    assert_eq!(outcome.outcome.conflicts, vec!["tracked.bin".to_string()]);
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"locally edited"
    );
}
