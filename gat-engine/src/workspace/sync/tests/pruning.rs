//! Removing directories that a sync emptied.

use crate::test_harness::git_repo;
use crate::test_harness::repository;
use crate::workspace::sync::SyncOptions;
use crate::workspace::sync::test_fixtures::{
    both_policies, preview, set_strategy, sync, track, untrack,
};
use gat_io::StateStore;

#[test]
fn deep_chain_removal_prunes_all_empty_ancestors() {
    for policy in both_policies() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a/b/c/file.bin", b"x");
        sync(&repo, &SyncOptions::default()).unwrap();

        untrack(&repo, "a/b/c/file.bin");
        let outcome = sync(
            &repo,
            &SyncOptions {
                policy,
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(outcome.removed, 1, "{policy:?}");
        assert!(!tmp.path().join("a").exists(), "{policy:?}");
    }
}

#[test]
fn untracked_sibling_file_blocks_pruning_above_it() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/b/c/file.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::write(tmp.path().join("a/b/keep.txt"), b"keep").unwrap();

    untrack(&repo, "a/b/c/file.bin");
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.removed, 1);
    assert!(!tmp.path().join("a/b/c").exists());
    assert!(tmp.path().join("a/b").exists());
    assert!(tmp.path().join("a/b/keep.txt").exists());
}

#[test]
fn two_removes_sharing_a_parent_prune_it_once() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/b/one.bin", b"1");
    track(&repo, "a/b/two.bin", b"2");
    sync(&repo, &SyncOptions::default()).unwrap();

    untrack(&repo, "a/b/one.bin");
    untrack(&repo, "a/b/two.bin");
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.removed, 2);
    assert!(!tmp.path().join("a").exists());
}

#[test]
fn sibling_branches_are_both_pruned() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/left/file.bin", b"l");
    track(&repo, "a/right/file.bin", b"r");
    sync(&repo, &SyncOptions::default()).unwrap();

    untrack(&repo, "a/left/file.bin");
    untrack(&repo, "a/right/file.bin");
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.removed, 2);
    assert!(!tmp.path().join("a").exists());
}

#[test]
fn unrelated_empty_directory_is_never_touched_by_sync_pruning() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/file.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::create_dir_all(tmp.path().join("unrelated")).unwrap();

    untrack(&repo, "a/file.bin");
    sync(&repo, &SyncOptions::default()).unwrap();

    assert!(!tmp.path().join("a").exists());
    assert!(tmp.path().join("unrelated").exists());
}

#[test]
fn repository_root_is_never_removed_when_the_last_root_file_is_deleted() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "root.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();

    untrack(&repo, "root.bin");
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.removed, 1);
    assert!(tmp.path().exists());
}

#[test]
fn dry_run_removal_performs_no_pruning() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/b/file.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();

    untrack(&repo, "a/b/file.bin");
    let outcome = preview(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.removed, 1);
    assert!(outcome.dry_run);
    assert!(tmp.path().join("a/b/file.bin").exists());
    assert!(tmp.path().join("a/b").exists());
}

#[test]
fn remove_conflict_without_force_leaves_file_and_directories_untouched() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a/b/file.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::write(tmp.path().join("a/b/file.bin"), b"locally edited").unwrap();

    untrack(&repo, "a/b/file.bin");
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.conflicts, vec!["a/b/file.bin".to_string()]);
    assert!(tmp.path().join("a/b/file.bin").exists());
    assert!(tmp.path().join("a/b").exists());
}

#[test]
fn remove_conflict_with_force_deletes_the_leaf_and_prunes_the_empty_chain() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a/b/file.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::write(tmp.path().join("a/b/file.bin"), b"locally edited").unwrap();

    untrack(&repo, "a/b/file.bin");
    let outcome = sync(
        &repo,
        &SyncOptions {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(outcome.conflicts.is_empty());
    assert_eq!(outcome.removed, 1);
    assert!(!tmp.path().join("a").exists());
}

#[test]
fn absent_before_sync_path_is_never_removed_or_pruned() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/b/file.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();
    // Simulate the path already being gone from both `gat.lock` and
    // materialized state *before* this sync run -- e.g. reconciled by
    // some earlier process -- while its now-empty directory is left
    // over on disk. `FileStatus::Absent` means sync must not touch it.
    std::fs::remove_file(tmp.path().join("a/b/file.bin")).unwrap();
    untrack(&repo, "a/b/file.bin");
    StateStore::open(repo.layout())
        .unwrap()
        .remove_exact(&[gat_core::lexical_path::GatPath::parse_canonical("a/b/file.bin").unwrap()])
        .unwrap();

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert!(outcome.did_nothing());
    assert!(tmp.path().join("a/b").exists());
}

/// Distinct from the case above: here the path *is* still materialized
/// (a real, still-tracked-until-now row), but the leaf has already been
/// deleted externally. The materialized row is still reconciled away, but
/// since *this sync* didn't unlink anything, its pre-existing empty
/// parent directory must not be pruned.
#[test]
fn trust_state_reconciles_a_materialized_row_whose_leaf_is_already_gone_without_pruning() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/b/file.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::remove_file(tmp.path().join("a/b/file.bin")).unwrap();

    untrack(&repo, "a/b/file.bin");
    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.removed, 1);
    assert!(tmp.path().join("a/b").exists());
}

#[test]
fn mixed_batch_only_prunes_ancestors_of_the_actually_removed_leaf() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/file.bin", b"a");
    track(&repo, "b/file.bin", b"b");
    sync(&repo, &SyncOptions::default()).unwrap();
    // "a/file.bin" is externally deleted before sync ever gets to
    // reconcile it (NotFound), "b/file.bin" is left alone for sync to
    // actually unlink.
    std::fs::remove_file(tmp.path().join("a/file.bin")).unwrap();

    untrack(&repo, "a/file.bin");
    untrack(&repo, "b/file.bin");
    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.removed, 2);
    // Only "b" (actually emptied by this sync) is pruned; "a" was
    // already empty before this sync ran and is left untouched.
    assert!(!tmp.path().join("b").exists());
    assert!(tmp.path().join("a").exists());
}

#[test]
fn clean_repeated_sync_performs_zero_remove_dir_attempts() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/b/file.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();

    gat_io::worktree_test_support::reset_remove_dir_attempts();
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert!(outcome.did_nothing());
    assert_eq!(gat_io::worktree_test_support::remove_dir_attempts(), 0);
}

/// Positive control for the zero-attempt tests: the counter observes the
/// pruning a removal performs on the same fixture.
#[test]
fn removal_sync_attempts_to_prune_emptied_directories() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/b/file.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();
    untrack(&repo, "a/b/file.bin");

    gat_io::worktree_test_support::reset_remove_dir_attempts();
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.removed, 1);
    assert!(gat_io::worktree_test_support::remove_dir_attempts() > 0);
    assert!(!tmp.path().join("a").exists());
}

#[test]
fn materialize_only_sync_performs_zero_remove_dir_attempts() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/b/file.bin", b"x");

    gat_io::worktree_test_support::reset_remove_dir_attempts();
    sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(gat_io::worktree_test_support::remove_dir_attempts(), 0);
}

#[test]
fn replace_only_sync_performs_zero_remove_dir_attempts() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    let entry = track(&repo, "a/b/file.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();
    track(&repo, entry.path.as_str(), b"replaced");

    gat_io::worktree_test_support::reset_remove_dir_attempts();
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.replaced, 1);
    assert_eq!(gat_io::worktree_test_support::remove_dir_attempts(), 0);
}

#[test]
fn dry_run_with_planned_removal_performs_zero_remove_dir_attempts() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a/b/file.bin", b"x");
    sync(&repo, &SyncOptions::default()).unwrap();
    untrack(&repo, "a/b/file.bin");

    gat_io::worktree_test_support::reset_remove_dir_attempts();
    let outcome = preview(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.removed, 1);
    assert_eq!(gat_io::worktree_test_support::remove_dir_attempts(), 0);
    assert!(tmp.path().join("a/b/file.bin").exists());
}
