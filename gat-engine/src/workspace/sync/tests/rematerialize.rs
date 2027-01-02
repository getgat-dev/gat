//! Recreating files under another materialization strategy.

use crate::test_harness::git_repo;
use crate::test_harness::repository;
use crate::workspace::sync::SyncOptions;
use crate::workspace::sync::test_fixtures::{
    evict, materialized_row, preview, set_strategy, sync, track,
};
use gat_core::lock::Lock;

#[test]
fn plain_sync_after_a_strategy_change_leaves_an_already_correct_file_alone() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    set_strategy(&repo, "symlink");
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert!(
        outcome.did_nothing(),
        "changing cache.materialization_strategy alone must not rewrite an \
         already-correct file: {outcome:?}"
    );
    assert!(
        !std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "the existing copy representation must not have been touched"
    );
}

#[test]
fn rematerialize_recreates_an_already_correct_file_copy_to_symlink() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    assert!(
        !std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    set_strategy(&repo, "symlink");
    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.rematerialized, 1);
    assert_eq!(outcome.replaced, 0);
    // See `sync_repair_and_rematerialize_repairs_the_object_then_rematerializes`
    // for why the actual-symlink assertion is Unix-only: elsewhere
    // `MaterializationMode::Symlink` falls back to a copy.
    #[cfg(unix)]
    assert!(
        std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "--rematerialize must recreate the file using the new strategy"
    );
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"hello");
}

#[test]
#[cfg(unix)]
fn rematerialize_recreates_an_already_correct_file_copy_to_hardlink() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    let entry = track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    set_strategy(&repo, "hardlink");
    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.rematerialized, 1);
    use std::os::unix::fs::MetadataExt;
    let obj = repo
        .resolved_cache_root()
        .unwrap()
        .object_path_for_test(&entry.oid);
    let dest_ino = std::fs::metadata(tmp.path().join("a.bin")).unwrap().ino();
    let obj_ino = std::fs::metadata(&obj).unwrap().ino();
    assert_eq!(
        dest_ino, obj_ino,
        "hardlink rematerialization must share the cache object's inode"
    );
}

#[test]
fn repeated_rematerialize_stays_clean_and_idempotent() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "symlink");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    let first = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();
    let second = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(first.rematerialized, 1);
    assert_eq!(second.rematerialized, 1);
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"hello");
}

#[test]
fn rematerialize_reports_a_conflict_instead_of_overwriting_a_local_edit() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"locally edited").unwrap();

    // Rematerialization uses a validating policy even when the ledger was
    // originally populated by a trust-state run.
    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.rematerialized, 0);
    assert_eq!(outcome.conflicts, vec!["a.bin".to_string()]);
    assert_eq!(
        std::fs::read(tmp.path().join("a.bin")).unwrap(),
        b"locally edited",
        "a conflicting local edit must never be silently overwritten by --rematerialize"
    );
}

#[test]
fn rematerialize_force_restores_a_locally_modified_file() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"locally edited").unwrap();

    // Validation exposes the local edit; force then resolves its conflict.
    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            force: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.rematerialized, 1);
    assert!(outcome.conflicts.is_empty());
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"hello");
}

#[test]
fn rematerialize_recovers_the_missing_object_before_recreating_the_file() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    let entry = track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    let obj = evict(&repo, &entry);

    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.rematerialized, 1);
    assert_eq!(outcome.recovered, 1);
    assert!(outcome.is_clean());
    assert_eq!(std::fs::read(obj).unwrap(), b"hello");
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"hello");
}

#[test]
fn rematerialize_leaves_the_file_untouched_when_the_cache_object_is_corrupted() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    let entry = track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    let cache_root = repo.resolved_cache_root().unwrap();
    let obj = cache_root.object_path_for_test(&entry.oid);
    cache_root
        .make_object_writable_for_test(&entry.oid)
        .unwrap();
    std::fs::write(&obj, b"XXXXX").unwrap();

    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.rematerialized, 0);
    assert_eq!(
        outcome.corrupted,
        vec![(
            gat_core::lexical_path::GatPath::parse_canonical("a.bin").unwrap(),
            entry.oid,
        )]
    );
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"hello");
}

#[test]
fn rematerialize_changed_desired_oid_uses_ordinary_replace() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    track(&repo, "a.bin", b"world");

    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.replaced, 1);
    assert_eq!(outcome.rematerialized, 0);
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"world");
}

#[test]
fn rematerialize_removed_desired_path_uses_ordinary_remove() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    repo.publish_lock_fixture(&Lock::default()).unwrap();

    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.removed, 1);
    assert_eq!(outcome.rematerialized, 0);
    assert!(!tmp.path().join("a.bin").exists());
}

#[test]
fn dry_run_rematerialize_reports_but_never_touches_disk_or_state() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    let before_meta = std::fs::symlink_metadata(tmp.path().join("a.bin")).unwrap();
    let before_stat = materialized_row(&repo, "a.bin");

    set_strategy(&repo, "symlink");
    let outcome = preview(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.rematerialized, 1);
    assert!(
        !std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "--dry-run must never actually change the file's representation"
    );
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"hello");
    let after_meta = std::fs::symlink_metadata(tmp.path().join("a.bin")).unwrap();
    assert_eq!(
        before_meta.modified().unwrap(),
        after_meta.modified().unwrap()
    );
    assert_eq!(materialized_row(&repo, "a.bin"), before_stat);
}

/// Preview must validate local edits just as mutating rematerialization does.
#[test]
fn dry_run_rematerialize_reports_a_conflict_after_trust_state_sync() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"locally edited").unwrap();

    let outcome = preview(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.rematerialized, 0);
    assert_eq!(outcome.conflicts, vec!["a.bin".to_string()]);
    assert_eq!(
        std::fs::read(tmp.path().join("a.bin")).unwrap(),
        b"locally edited"
    );
}

#[test]
#[cfg(unix)]
fn a_failed_rematerialize_attempt_leaves_the_original_file_intact() {
    if !test_support_git::permission_denial_is_enforced() {
        return;
    }
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "dir/a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    let dir = tmp.path().join("dir");
    let original = std::fs::read(dir.join("a.bin")).unwrap();

    // Make the destination directory read-only so building the new
    // temp-sibling representation fails outright -- this must never
    // remove or truncate the pre-existing, still-valid a.bin.
    use std::os::unix::fs::PermissionsExt;
    let writable = std::fs::metadata(&dir).unwrap().permissions();
    let mut readonly = writable.clone();
    readonly.set_mode(0o500);
    std::fs::set_permissions(&dir, readonly).unwrap();

    let result = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    );

    std::fs::set_permissions(&dir, writable).unwrap();

    assert!(
        result.is_err(),
        "expected the rematerialize attempt to fail while the directory was read-only"
    );
    assert_eq!(
        std::fs::read(dir.join("a.bin")).unwrap(),
        original,
        "a failed rematerialize attempt must never destroy the original file"
    );
    assert_eq!(
        std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>(),
        vec![std::ffi::OsString::from("a.bin")],
        "a failed rematerialize must leave no temp file/directory behind"
    );
}

/// An untracked sibling whose name looks like a temp path
/// (`<dest>.gat-rematerialize-tmp`) is ordinary user data: rematerializing
/// the destination never touches it.
#[test]
fn rematerialize_leaves_an_untracked_temp_named_sibling_alone() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    let sentinel_path = tmp.path().join("a.bin.gat-rematerialize-tmp");
    std::fs::write(&sentinel_path, b"do not touch me").unwrap();

    set_strategy(&repo, "symlink");
    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.rematerialized, 1);
    assert_eq!(
        std::fs::read(&sentinel_path).unwrap(),
        b"do not touch me",
        "a temp-named sibling must be treated as an ordinary user file"
    );
    // See the copy->symlink test above for why this is Unix-only.
    #[cfg(unix)]
    assert!(
        std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}
