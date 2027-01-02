mod common;

use common::repository;
use gat_command::{SyncError, SyncOutcome, SyncRequest};
use gat_core::lexical_path::GatSubpath;
use gat_core::progress::NoopProgress;
use gat_core::selection::Selection;
use gat_engine::{
    DesiredRevisionError, LockFailureKind, RepoSnapshotErrorKind, Repository,
    RepositoryAccessFailureKind,
};

fn sync(repo: &Repository, selection: Selection, dry_run: bool) -> Result<SyncOutcome, SyncError> {
    gat_command::sync(
        repo,
        SyncRequest {
            selection: selection.into(),
            force: false,
            dry_run,
            trust_state: false,
            fetch: false,
            repair: false,
            remote: None,
            rematerialize: false,
        },
        &NoopProgress,
    )
}

#[test]
fn dry_run_stays_desired_free_and_does_not_create_state() {
    let (tmp, repo) = repository();
    let outcome = sync(&repo, Selection::root(), true).unwrap();
    assert!(outcome.outcome.dry_run);
    assert!(!tmp.path().join(".gat/state/state.sqlite3").exists());
}

const RESERVED: &str = "vendor/.GiT/config";

fn invalid_lock() -> String {
    format!(
        "{}\n{}\t{RESERVED}\n",
        gat_core::lock::VERSION,
        "0".repeat(64)
    )
}

#[test]
fn dry_run_identifies_a_reserved_path_even_outside_the_selection() {
    let (tmp, repo) = repository();
    std::fs::write(tmp.path().join("gat.lock"), invalid_lock()).unwrap();
    let other =
        Selection::from_scope_patterns(GatSubpath::normalize("other").unwrap(), vec![], vec![]);
    for selection in [Selection::root(), other] {
        let error = sync(&repo, selection, true).unwrap_err();
        let SyncError::Acquisition(error) = error else {
            panic!("expected a lock acquisition error, got {error:?}");
        };
        assert!(matches!(
            error.kind(),
            RepoSnapshotErrorKind::Lock(LockFailureKind::GitDirectoryPath { path }) if path == RESERVED
        ));
    }
    assert!(!tmp.path().join(".gat").exists());
}

#[test]
fn sync_rejects_reserved_paths_before_reshaping_the_lock() {
    let (tmp, repo) = repository();
    common::set_lock_shard_levels(&repo, 1);
    let lock = tmp.path().join("gat.lock");
    let original = invalid_lock();
    std::fs::write(&lock, &original).unwrap();

    let error = sync(&repo, Selection::root(), false).unwrap_err();
    assert_eq!(std::fs::read_to_string(lock).unwrap(), original);
    let SyncError::DesiredRevision(DesiredRevisionError::Access(error)) = error else {
        panic!("expected a lock access error, got {error:?}");
    };
    assert!(matches!(
        error.kind(),
        RepositoryAccessFailureKind::Lock(LockFailureKind::GitDirectoryPath { path }) if path == RESERVED
    ));
}

#[test]
fn hook_reconciliation_is_clean_for_an_empty_repository() {
    let (_tmp, repo) = repository();
    let outcome = gat_command::hook(&repo, &NoopProgress).unwrap();

    assert!(outcome.is_clean());
    assert_eq!(outcome.fetched, 0);
}
