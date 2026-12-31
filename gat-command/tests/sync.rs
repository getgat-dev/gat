mod common;

use common::repository;
use gat_command::SyncRequest;
use gat_core::progress::NoopProgress;
use gat_core::selection::Selection;

#[test]
fn dry_run_stays_desired_free_and_does_not_create_state() {
    let (tmp, repo) = repository();
    let outcome = gat_command::sync(
        &repo,
        SyncRequest {
            selection: Selection::root().into(),
            force: false,
            dry_run: true,
            trust_state: false,
            fetch: false,
            repair: false,
            remote: None,
            rematerialize: false,
        },
        &NoopProgress,
    )
    .unwrap();

    assert!(outcome.outcome.dry_run);
    assert!(!tmp.path().join(".gat/state/state.sqlite3").exists());
}

#[test]
fn hook_reconciliation_is_clean_for_an_empty_repository() {
    let (_tmp, repo) = repository();
    let outcome = gat_command::hook(&repo, &NoopProgress).unwrap();

    assert!(outcome.is_clean());
    assert_eq!(outcome.fetched, 0);
}
