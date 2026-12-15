use std::path::Path;

use gat_command::{GcError, GcRequest, gc};
use gat_core::history::HistoryRequest;
use gat_core::name::RemoteName;
use gat_core::progress::NoopProgress;
use gat_engine::Repository;

fn git(dir: &Path, args: &[&str]) {
    test_support_git::run_git(dir, args);
}

fn repository() -> (tempfile::TempDir, Repository) {
    let temp = test_support_git::empty_git_repo();
    git(
        temp.path(),
        &["commit", "-q", "--allow-empty", "-m", "initial"],
    );
    let repo = gat_engine::test_support::repository(temp.path());
    (temp, repo)
}

#[test]
fn gc_maps_engine_report_into_command_outcome() {
    let (_temp, repo) = repository();
    let outcome = gc(
        &repo,
        GcRequest {
            repositories: Vec::new(),
            dry_run: true,
            unsafe_override: false,
            remote: None,
            history: HistoryRequest::CommandDefault,
        },
        &NoopProgress,
    )
    .unwrap();

    assert!(outcome.dry_run);
    assert!(outcome.remote.is_none());
    assert_eq!(outcome.report.deleted, 0);
    assert_eq!(outcome.report.uncertain, 0);
    assert!(!outcome.report.incomplete());
    assert!(!outcome.report.forced_incomplete_keep_set);
}

#[test]
fn gc_preserves_typed_remote_errors() {
    let (_temp, repo) = repository();
    for dry_run in [false, true] {
        let error = gc(
            &repo,
            GcRequest {
                repositories: Vec::new(),
                dry_run,
                unsafe_override: false,
                remote: Some(RemoteName::from_string("missing".to_string())),
                history: HistoryRequest::CommandDefault,
            },
            &NoopProgress,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            GcError::Engine(gat_engine::GcError::RemoteCatalog(
                gat_engine::RemoteCatalogError::UnknownOverride(_)
            ))
        ));
    }
}
