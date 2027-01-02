//! Which files an ordinary or trusting sync replaces, keeps or reports.

use crate::StateFailureKind;
use crate::repository_mutation::record_materialized_for_test as record_materialized;
use crate::test_harness::git_repo;
use crate::test_harness::repository;
#[cfg(unix)]
use crate::workspace::sync::WorktreePathFailureKind;
#[cfg(unix)]
use crate::workspace::sync::test_fixtures::evict;
use crate::workspace::sync::test_fixtures::{
    both_policies, ingest, materialized_has_proof, materialized_paths, one_row_windows, preview,
    previewed_sync, scoped_to, set_strategy, sync, sync_or_preview, sync_or_preview_with_limits,
    test_operation, track, untrack,
};
use crate::workspace::sync::{SyncErrorKind, SyncOptions};
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::lock::Lock;
use gat_core::progress::{ActivityBackend, ProgressActivity, ProgressTask};
use gat_io::{hash_file_call_count, with_exclusive_hash_file_call_count};

fn clear_materialized_stat(root: &std::path::Path, path: &str) {
    gat_io::state_test_support::clear_materialized_proof(
        &root.join(".gat/state/state.sqlite3"),
        path,
    );
}

/// Decision precedence must agree between preview and streaming execution.
/// Removal never needs cache bytes, even if its former object is unusable.
#[test]
fn conflict_precedence_across_intents_cache_states_and_force() {
    for intent in ["replace", "rematerialize", "remove"] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        let cache = repo.resolved_cache_root().unwrap();
        let mut cases = Vec::new();
        let mut prior_entries = Vec::new();
        let mut desired = Lock::default();
        for cache_state in ["corrupt", "missing", "valid"] {
            let path = format!("{cache_state}.bin");
            // Distinct contents keep cache mutations local to each case.
            let prior_bytes = format!("prior-{cache_state}");
            let prior = Entry {
                path: GatPath::parse_canonical(&path).unwrap(),
                oid: ingest(&repo, prior_bytes.as_bytes()).oid,
            };
            std::fs::write(tmp.path().join(&path), prior_bytes.as_bytes()).unwrap();
            prior_entries.push(prior.clone());
            let expected_bytes = if intent == "replace" {
                format!("desired-{cache_state}")
            } else {
                prior_bytes
            };
            let entry = if intent == "replace" {
                Entry {
                    path: prior.path,
                    oid: ingest(&repo, expected_bytes.as_bytes()).oid,
                }
            } else {
                prior
            };
            if intent != "remove" {
                desired.upsert(entry.path.clone(), entry.oid);
            }
            let object = cache.object_path_for_test(&entry.oid);
            match cache_state {
                "missing" => std::fs::remove_file(object).unwrap(),
                "corrupt" => {
                    cache.make_object_writable_for_test(&entry.oid).unwrap();
                    std::fs::write(object, b"broken").unwrap();
                }
                _ => {}
            }
            cases.push((cache_state, entry, expected_bytes));
        }
        record_materialized(&repo, &prior_entries).unwrap();
        repo.publish_lock_fixture(&desired).unwrap();
        for (_, entry, _) in &cases {
            std::fs::write(tmp.path().join(entry.path.as_str()), b"local").unwrap();
        }
        // Non-forced execution and preview preserve all files, allowing the
        // same three independent cases to feed each subsequent sync call.
        for force in [false, true] {
            for dry_run in [true, false] {
                let outcome = sync_or_preview(
                    dry_run,
                    &repo,
                    &SyncOptions {
                        policy: crate::ReconciliationPolicy::Validate {
                            rematerialize: intent == "rematerialize",
                        },
                        force,
                        ..Default::default()
                    },
                )
                .unwrap();
                let context = format!("{intent}/force={force}/dry_run={dry_run}");
                let mut conflicts = Vec::new();
                let mut missing = Vec::new();
                let mut corrupted = Vec::new();
                let mut changes = 0;
                for (cache_state, entry, expected_bytes) in &cases {
                    let changed = match (*cache_state, intent, force) {
                        ("corrupt", "replace" | "rematerialize", _) => {
                            corrupted.push((entry.path.clone(), entry.oid));
                            false
                        }
                        (_, _, false) => {
                            conflicts.push(entry.path.clone());
                            false
                        }
                        ("missing", "replace" | "rematerialize", true) => {
                            missing.push((entry.path.clone(), entry.oid));
                            false
                        }
                        _ => true,
                    };
                    changes += usize::from(changed);
                    let path = tmp.path().join(entry.path.as_str());
                    if changed && !dry_run && intent == "remove" {
                        assert!(!path.exists(), "{context}/{cache_state}");
                    } else {
                        let expected = if changed && !dry_run {
                            expected_bytes.as_bytes()
                        } else {
                            b"local"
                        };
                        assert_eq!(
                            std::fs::read(path).unwrap(),
                            expected,
                            "{context}/{cache_state}"
                        );
                    }
                }
                assert_eq!(outcome.conflicts, conflicts, "{context}");
                assert_eq!(outcome.missing, missing, "{context}");
                assert_eq!(outcome.corrupted, corrupted, "{context}");
                assert_eq!(outcome.materialized, 0, "{context}");
                assert_eq!(
                    outcome.replaced,
                    if intent == "replace" { changes } else { 0 },
                    "{context}"
                );
                assert_eq!(
                    outcome.rematerialized,
                    if intent == "rematerialize" {
                        changes
                    } else {
                        0
                    },
                    "{context}"
                );
                assert_eq!(
                    outcome.removed,
                    if intent == "remove" { changes } else { 0 },
                    "{context}"
                );
            }
        }
    }
}

#[test]
fn initial_sync_materializes_every_tracked_file() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.materialized, 1);
    assert!(outcome.is_clean());
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"hello");
}

#[test]
fn lock_change_replaces_materialized_file() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    track(&repo, "a.bin", b"world");
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.replaced, 1);
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"world");
}

#[test]
fn removed_lock_entry_deletes_the_file() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    repo.publish_lock_fixture(&Lock::default()).unwrap();
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.removed, 1);
    assert!(!tmp.path().join("a.bin").exists());
}

#[test]
fn default_validation_restores_missing_working_file() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.materialized, 1);
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"hello");
}

/// Trusting state skips unchanged paths only. Whatever changed in the
/// lock, an edited or unmanaged file in the way is a conflict that only
/// `--force` resolves, and no unchanged path is inspected to find it.
#[test]
fn trust_state_protects_the_files_of_changed_paths() {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Updated,
        Removed,
        NewlyTracked,
    }
    for change in [Change::Updated, Change::Removed, Change::NewlyTracked] {
        for limits in [crate::limits::ExecutionLimits::default(), one_row_windows()] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            for name in ["clean", "edited", "gone"] {
                track(&repo, name, name.as_bytes());
            }
            if !matches!(change, Change::NewlyTracked) {
                track(&repo, "target", b"managed");
            }
            sync(&repo, &SyncOptions::default()).unwrap();
            match change {
                Change::Updated | Change::NewlyTracked => {
                    track(&repo, "target", b"next");
                }
                Change::Removed => untrack(&repo, "target"),
            }
            std::fs::write(tmp.path().join("edited"), b"unnoticed").unwrap();
            std::fs::remove_file(tmp.path().join("gone")).unwrap();
            let target = tmp.path().join("target");
            std::fs::write(&target, b"local data").unwrap();
            let ledger = materialized_paths(&repo);

            for force in [false, true] {
                for dry_run in [true, false] {
                    let context = format!("{change:?} force={force} dry_run={dry_run}");
                    let before = gat_io::worktree_test_support::status_probes();
                    let outcome = sync_or_preview_with_limits(
                        dry_run,
                        &repo,
                        &SyncOptions {
                            force,
                            policy: crate::ReconciliationPolicy::TrustState,
                            ..Default::default()
                        },
                        limits,
                    )
                    .unwrap();
                    let probes = gat_io::worktree_test_support::status_probes() - before;
                    assert_eq!(probes, 1, "{context}");
                    let changes = (outcome.materialized, outcome.replaced, outcome.removed);
                    if force {
                        assert!(outcome.is_clean(), "{context}");
                        let expected = match change {
                            Change::Updated | Change::NewlyTracked => (0, 1, 0),
                            Change::Removed => (0, 0, 1),
                        };
                        assert_eq!(changes, expected, "{context}");
                    } else {
                        assert_eq!(outcome.conflicts, ["target"], "{context}");
                        assert_eq!(changes, (0, 0, 0), "{context}");
                    }
                    if !force || dry_run {
                        assert_eq!(std::fs::read(&target).unwrap(), b"local data");
                        assert_eq!(materialized_paths(&repo), ledger, "{context}");
                    }
                }
            }
            match change {
                Change::Updated | Change::NewlyTracked => {
                    assert_eq!(std::fs::read(&target).unwrap(), b"next");
                }
                Change::Removed => assert!(!target.exists()),
            }
            assert_eq!(
                std::fs::read(tmp.path().join("edited")).unwrap(),
                b"unnoticed"
            );
            assert!(!tmp.path().join("gone").exists());
        }
    }
}

/// Under trusted state a missing object can come from a changed path's
/// own file, but an unchanged file is not read even if it has the bytes.
#[test]
fn trust_state_recovers_objects_only_from_changed_paths() {
    for limits in [crate::limits::ExecutionLimits::default(), one_row_windows()] {
        for (source, recovered) in [("changed", 1), ("clean", 0)] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            track(&repo, "clean", b"clean");
            sync(&repo, &SyncOptions::default()).unwrap();
            let wanted = track(&repo, "a", source.as_bytes());
            if source == "changed" {
                track(&repo, "changed", b"changed");
                std::fs::write(tmp.path().join("changed"), b"changed").unwrap();
            }
            let root = repo.resolved_cache_root().unwrap();
            root.make_object_writable_for_test(&wanted.oid).unwrap();
            std::fs::remove_file(root.object_path_for_test(&wanted.oid)).unwrap();

            let opts = SyncOptions {
                policy: crate::ReconciliationPolicy::TrustState,
                ..Default::default()
            };
            let outcome = previewed_sync(&repo, &opts, limits, source);
            assert_eq!(outcome.recovered, recovered, "{source}");
            assert_eq!(outcome.materialized, recovered, "{source}");
            assert_eq!(outcome.missing.is_empty(), source == "changed");
        }
    }
}

#[test]
fn trust_state_does_not_restore_missing_matching_file() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();

    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(outcome.did_nothing());
    assert!(!tmp.path().join("a.bin").exists());
}

#[test]
fn trust_state_does_not_report_local_modification_when_lock_matches_materialized() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"locally edited").unwrap();

    let outcome = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(outcome.did_nothing());
    assert_eq!(
        std::fs::read(tmp.path().join("a.bin")).unwrap(),
        b"locally edited"
    );
}

/// A warm, clean default (`ReconciliationPolicy::Validate`) sync reuses each
/// file's safe cached stat and calls the file hasher exactly zero times
/// (the definition of done: "Default clean validated sync ... hashes
/// zero managed-file bytes after warm-up").
#[test]
fn clean_validated_sync_hashes_zero_files() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    sync(&repo, &SyncOptions::default()).unwrap();

    with_exclusive_hash_file_call_count(|| {
        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert!(outcome.did_nothing());
        assert_eq!(hash_file_call_count(), 0);
    });
}

#[test]
fn validate_detects_size_changes_without_hashing() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    sync(&repo, &SyncOptions::default()).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"hello, longer").unwrap();

    with_exclusive_hash_file_call_count(|| {
        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert_eq!(outcome.conflicts, vec!["a.bin".to_string()]);
        assert_eq!(hash_file_call_count(), 0);
    });
}

#[test]
fn validate_detects_same_size_content_changes_via_hash_fallback() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    sync(&repo, &SyncOptions::default()).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"HELLO").unwrap();

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.conflicts, vec!["a.bin".to_string()]);
}

#[test]
fn metadata_only_drift_hashes_once_then_reuses_the_refreshed_stat() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    assert!(materialized_has_proof(&repo, "a.bin"));

    let path = tmp.path().join("a.bin");
    std::fs::write(&path, b"hello").unwrap();

    with_exclusive_hash_file_call_count(|| {
        let first = sync(&repo, &SyncOptions::default()).unwrap();
        assert!(first.did_nothing());
        // Same-size content is ambiguous from stat alone -- exactly one
        // verifying hash is expected to prove it's actually unchanged
        // and refresh the stamp.
        assert_eq!(hash_file_call_count(), 1);
    });

    with_exclusive_hash_file_call_count(|| {
        let second = sync(&repo, &SyncOptions::default()).unwrap();

        assert!(second.did_nothing());
        // The refreshed stamp from `first` must now be reusable
        // stat-only.
        assert_eq!(hash_file_call_count(), 0);
    });
}

#[test]
fn dry_run_validate_does_not_persist_stat_refreshes() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    clear_materialized_stat(tmp.path(), "a.bin");
    assert!(!materialized_has_proof(&repo, "a.bin"));

    let outcome = preview(&repo, &SyncOptions::default()).unwrap();

    assert!(outcome.did_nothing());
    assert!(!materialized_has_proof(&repo, "a.bin"));
}

#[test]
fn path_scoped_sync_still_reconciles_gitignore_from_the_full_lock() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "data/a.bin", b"a");
    track(&repo, "other.bin", b"b");

    sync(
        &repo,
        &SyncOptions {
            selection: gat_core::selection::Selection::from_scope_patterns(
                gat_core::lexical_path::GatSubpath::normalize(std::path::Path::new("data"))
                    .unwrap(),
                Vec::new(),
                Vec::new(),
            ),
            ..Default::default()
        },
    )
    .unwrap();

    let gitignore = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(gitignore.contains("/data/a.bin\n"));
    assert!(gitignore.contains("/other.bin\n"));
}

#[test]
fn force_overwrites_a_local_modification() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"locally edited").unwrap();
    track(&repo, "a.bin", b"world");

    let outcome = sync(
        &repo,
        &SyncOptions {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(outcome.conflicts.is_empty());
    assert_eq!(outcome.replaced, 1);
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"world");
}

#[test]
fn dry_run_reports_without_touching_disk() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");

    let outcome = preview(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.materialized, 1);
    assert!(!tmp.path().join("a.bin").exists());
}

/// Unix only: a copy fallback would also match by content, and std
/// exposes file identity (`number_of_links`, `file_index`) on Windows
/// only behind an unstable feature.
#[test]
#[cfg(unix)]
fn hardlink_mode_shares_the_cache_object() {
    use std::os::unix::fs::MetadataExt;
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "hardlink");
    let entry = track(&repo, "a.bin", b"hello");

    sync(&repo, &SyncOptions::default()).unwrap();

    let obj = repo
        .resolved_cache_root()
        .unwrap()
        .object_path_for_test(&entry.oid);
    assert_eq!(
        std::fs::metadata(tmp.path().join("a.bin")).unwrap().ino(),
        std::fs::metadata(&obj).unwrap().ino()
    );
}

#[test]
#[cfg(unix)]
fn symlink_mode_materializes_a_symlink() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "symlink");
    track(&repo, "a.bin", b"hello");

    sync(&repo, &SyncOptions::default()).unwrap();

    assert!(
        std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Only a link to the exact cache object is a valid materialization.
    let outcome = sync(&repo, &SyncOptions::default()).unwrap();
    assert_eq!(outcome.materialized, 0);
    assert_eq!(outcome.replaced, 0);
    assert!(
        std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "a correct symlink materialization must not be touched by revalidation"
    );
}

/// Links hold absolute paths, so moving the repository breaks every one of
/// them. None holds local edits that a sync would have to protect.
#[test]
#[cfg(unix)]
fn a_sync_after_moving_the_repository_relinks_its_files() {
    for remove_state in [false, true] {
        let tmp = git_repo();
        let parent = tempfile::tempdir().unwrap();
        let repo = repository(tmp.path());
        set_strategy(&repo, "symlink");
        for (path, content) in [("kept", "one"), ("replaced", "two"), ("retired", "three")] {
            track(&repo, path, content.as_bytes());
        }
        sync(&repo, &SyncOptions::default()).unwrap();
        let root = parent.path().join("moved");
        std::fs::rename(tmp.path(), &root).unwrap();
        if remove_state {
            std::fs::remove_dir_all(root.join(".gat/state")).unwrap();
        }

        let repo = repository(&root);
        if !remove_state {
            track(&repo, "replaced", b"new");
            untrack(&repo, "retired");
        }
        let outcome = previewed_sync(
            &repo,
            &SyncOptions::default(),
            crate::limits::ExecutionLimits::default(),
            "moved repository",
        );

        assert!(outcome.is_clean(), "{outcome:?}");
        assert_eq!(std::fs::read(root.join("kept")).unwrap(), b"one");
        let expected: &[u8] = if remove_state { b"two" } else { b"new" };
        assert_eq!(std::fs::read(root.join("replaced")).unwrap(), expected);
        assert_eq!(root.join("retired").is_symlink(), remove_state);
        let warm = sync(&repo, &SyncOptions::default()).unwrap();
        assert_eq!((warm.replaced, warm.materialized), (0, 0));
    }
}

#[test]
#[cfg(unix)]
fn a_managed_link_requires_its_object_even_on_a_warm_sync() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "symlink");
    let entry = track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    let object = evict(&repo, &entry);
    for dry_run in [true, false] {
        let outcome = sync_or_preview(dry_run, &repo, &SyncOptions::default()).unwrap();
        assert_eq!(outcome.missing, [(entry.path.clone(), entry.oid)]);
        assert_eq!(outcome.recovered, 0);
        assert_eq!(
            std::fs::read_link(tmp.path().join("a.bin")).unwrap(),
            object
        );
    }
}

#[test]
fn copy_mode_produces_a_writable_file() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");

    sync(&repo, &SyncOptions::default()).unwrap();

    let meta = std::fs::metadata(tmp.path().join("a.bin")).unwrap();
    assert!(!meta.permissions().readonly());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(meta.permissions().mode() & 0o200, 0);
    }
}

#[test]
fn paths_with_spaces_and_non_ascii_are_synced() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "dir with space/héllo 世界.bin", b"hi");

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(outcome.materialized, 1);
    assert!(tmp.path().join("dir with space/héllo 世界.bin").exists());
}

#[test]
fn force_does_not_fix_a_corrupted_cache_object() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"locally edited").unwrap();

    let world = track(&repo, "a.bin", b"world");
    let cache_root = repo.resolved_cache_root().unwrap();
    let obj = cache_root.object_path_for_test(&world.oid);
    cache_root
        .make_object_writable_for_test(&world.oid)
        .unwrap();
    std::fs::write(&obj, b"XXXXX").unwrap();

    let outcome = sync(
        &repo,
        &SyncOptions {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(
        outcome.corrupted,
        vec![(
            gat_core::lexical_path::GatPath::parse_canonical("a.bin").unwrap(),
            world.oid,
        )]
    );
    assert_eq!(
        std::fs::read(tmp.path().join("a.bin")).unwrap(),
        b"locally edited"
    );
}

/// A traversal path planted directly in materialized state must fail
/// closed as corrupt state before any removal is attempted, leaving the
/// file outside the worktree untouched.
#[test]
fn confine_rejects_traversal_for_remove() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    let victim = tempfile::NamedTempFile::new_in(tmp.path().parent().unwrap())
        .unwrap()
        .into_temp_path();
    std::fs::write(&victim, b"preserve").unwrap();
    let name = victim.file_name().unwrap().to_str().unwrap();

    // Bypass the `GatPath` boundary by writing the row directly; opening
    // the store first creates the schema.
    drop(gat_io::StateStore::open(repo.layout()).unwrap());
    gat_io::state_test_support::insert_raw_materialized_row(
        &tmp.path().join(".gat/state/state.sqlite3"),
        &format!("../{name}"),
        &[0xaau8; 32],
    );

    // An empty desired lock makes the planted row a removal candidate.
    repo.publish_lock_fixture(&Lock::default()).unwrap();

    let result = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    );
    assert!(
        result.is_err(),
        "sync with a traversal path in the materialized state must fail"
    );
    let err = result.unwrap_err();
    assert_eq!(
        err.kind(),
        &SyncErrorKind::State(StateFailureKind::Corrupt),
        "invalid persisted traversal must fail closed as corrupt state"
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"preserve");
}

#[test]
#[cfg(unix)]
fn materialize_rejects_symlinked_parent_path() {
    use std::os::unix::fs::symlink;

    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "link/out.bin", b"hello");

    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), tmp.path().join("link")).unwrap();

    let err = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(
        err.kind(),
        &SyncErrorKind::WorktreePath {
            kind: WorktreePathFailureKind::SymlinkAncestor,
            path: "link/out.bin".to_string(),
        },
        "expected symlink-ancestor rejection"
    );
    assert!(
        !outside.path().join("out.bin").exists(),
        "sync must not write outside the repository via symlinked parent"
    );
}

/// Cancel at the named phase, or on the first completed path.
fn cancel_sync_at(
    repo: &crate::Repository,
    opts: &SyncOptions,
    phase: Option<ProgressActivity>,
) -> crate::SyncError {
    struct CancelAt {
        cancellation: crate::TransferCancellation,
        phase: Option<ProgressActivity>,
    }
    impl ActivityBackend for CancelAt {
        fn set_activity(&self, activity: &ProgressActivity) {
            if self.phase.as_ref() == Some(activity) {
                self.cancellation.cancel();
            }
        }
        fn inc(&self, _: u64) {
            if self.phase.is_none() {
                self.cancellation.cancel();
            }
        }
        fn finish(&self) {}
    }
    let task = ProgressTask::from_backend(std::sync::Arc::new(CancelAt {
        cancellation: repo.cancellation.clone(),
        phase,
    }));
    let error = crate::workspace::sync::sync_from_snapshot(
        &mut test_operation(repo, crate::session::Session::for_test()),
        opts,
        Some(&task.handle()),
    )
    .unwrap_err();
    assert_eq!(
        error.kind(),
        &SyncErrorKind::MutationAuthority(crate::SyncMutationAuthorityFailureKind::Cancelled)
    );
    error
}

#[test]
fn cancelling_while_loading_state_stops_before_the_update() {
    for phase in [
        ProgressActivity::LoadingMaterializedState,
        ProgressActivity::LoadingTrackedState,
    ] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a", b"content");
        let error = cancel_sync_at(&repo, &scoped_to("absent"), Some(phase.clone()));
        assert!(error.completed().is_none());
        let state = gat_io::StateStore::open_if_exists(repo.layout()).unwrap();
        if phase == ProgressActivity::LoadingMaterializedState {
            assert!(state.is_none());
        } else {
            assert!(!state.unwrap().has_dirty().unwrap());
        }
    }
}

#[test]
fn cancelling_at_checkout_or_after_its_last_file_leaves_gitignore_untouched() {
    for (scope, phase) in [
        ("absent", Some(ProgressActivity::ReconcilingWorkingTree)),
        ("a", None),
    ] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a", b"content");
        let ignore = tmp.path().join(".gitignore");
        std::fs::write(&ignore, b"# local rules\n").unwrap();
        let before_files = phase.is_some();
        let error = cancel_sync_at(&repo, &scoped_to(scope), phase);
        let completed = error.completed().unwrap();
        assert_eq!(completed.materialized, usize::from(!before_files));
        assert!(completed.gitignore.is_none());
        assert_eq!(std::fs::read(ignore).unwrap(), b"# local rules\n");
        if before_files {
            assert!(!tmp.path().join("a").exists());
        } else {
            assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"content");
            assert_eq!(materialized_paths(&repo), ["a"]);
        }
    }
}

#[test]
fn cancelling_within_a_window_stops_before_the_next_file() {
    for policy in both_policies() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        for name in ["a", "b", "c"] {
            track(&repo, name, name.as_bytes());
        }
        let opts = SyncOptions {
            policy,
            ..Default::default()
        };
        let error = cancel_sync_at(&repo, &opts, None);
        assert_eq!(error.completed().unwrap().materialized, 1);
        assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"a");
        assert!(!tmp.path().join("b").exists());
        assert!(!tmp.path().join("c").exists());
        assert_eq!(materialized_paths(&repo), ["a"], "{policy:?}");
    }
}

#[test]
#[cfg(unix)]
fn remove_rejects_symlinked_parent_path() {
    use std::os::unix::fs::symlink;

    let tmp = git_repo();
    let repo = repository(tmp.path());
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("victim.bin");
    std::fs::write(&outside_file, b"outside").unwrap();
    symlink(outside.path(), tmp.path().join("link")).unwrap();

    record_materialized(
        &repo,
        &[Entry {
            path: gat_core::lexical_path::GatPath::parse_canonical("link/victim.bin").unwrap(),
            oid: gat_core::oid::Oid::from_hex(&"a".repeat(64)).unwrap(),
        }],
    )
    .unwrap();
    repo.publish_lock_fixture(&Lock::default()).unwrap();

    let err = sync(
        &repo,
        &SyncOptions {
            policy: crate::ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(
        err.kind(),
        &SyncErrorKind::WorktreePath {
            kind: WorktreePathFailureKind::SymlinkAncestor,
            path: "link/victim.bin".to_string(),
        },
        "expected symlink-ancestor rejection"
    );
    assert!(
        outside_file.exists(),
        "sync must not remove outside files via symlinked parent"
    );
}

#[test]
#[cfg(unix)]
fn dangling_symlink_leaf_is_replaced_with_force() {
    use std::os::unix::fs::symlink;

    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    // The target deliberately never exists (that's the "dangling"
    // under test), but it's still rooted under this test's own
    // owned `tmp`, not a shared `/tmp` path another process could
    // race to create.
    symlink(tmp.path().join("missing-target"), tmp.path().join("a.bin")).unwrap();

    // A symlink leaf is never followed and hashed as though its
    // target were the managed file: it is reported as a conflict and
    // may only be replaced through the explicit `--force` policy.
    let outcome = sync(
        &repo,
        &SyncOptions {
            force: true,
            ..SyncOptions::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.replaced, 1);
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"hello");
    assert!(
        !std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
#[cfg(unix)]
fn symlink_leaf_is_replaced_safely_on_replace() {
    use std::os::unix::fs::symlink;

    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("outside.bin");
    std::fs::write(&outside_file, b"hello").unwrap();
    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
    symlink(&outside_file, tmp.path().join("a.bin")).unwrap();

    track(&repo, "a.bin", b"world");
    // A symlink leaf is never followed: it is reported as a conflict
    // and may only be replaced through the explicit `--force` policy.
    let outcome = sync(
        &repo,
        &SyncOptions {
            force: true,
            ..SyncOptions::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.replaced, 1);
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"world");
    assert_eq!(std::fs::read(&outside_file).unwrap(), b"hello");
    assert!(
        !std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}
