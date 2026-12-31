//! Files and directories taking each other's place.

use crate::test_harness::git_repo;
use crate::test_harness::repository;
#[cfg(unix)]
use crate::workspace::sync::test_fixtures::preview;
use crate::workspace::sync::test_fixtures::{
    both_policies, edit_preserving_stat, evict, ingest, materialized_paths, obstructed,
    one_row_windows, previewed_sync, scoped_to, set_strategy, sync, sync_or_preview_with_limits,
    track, untrack,
};
use crate::workspace::sync::{Obstruction, SyncOptions};
#[cfg(unix)]
use crate::workspace::sync::{SyncErrorKind, WorktreePathFailureKind};
use gat_core::lexical_path::GatPath;
use gat_io::StateStore;

/// Both policies with production windows, which plan a whole transition
/// before applying it, and with one-row windows, which apply each action
/// before planning the next path and split removals from publications.
fn transition_cases()
-> impl Iterator<Item = (crate::ReconciliationPolicy, crate::limits::ExecutionLimits)> {
    both_policies().into_iter().flat_map(|policy| {
        [crate::limits::ExecutionLimits::default(), one_row_windows()]
            .map(|limits| (policy, limits))
    })
}

/// With nothing planned for removal beneath it, a directory in a desired
/// file's place cannot clear, so the preview reports it as obstructed
/// without reading it, exactly as execution does, even when it is
/// unreadable. `--rematerialize` previews through the same sink when it
/// follows a transfer.
#[cfg(unix)]
#[test]
fn an_unreadable_directory_in_the_way_is_obstructed_in_preview_and_execution() {
    if !test_support_git::permission_denial_is_enforced() {
        return;
    }
    use std::os::unix::fs::PermissionsExt as _;
    for policy in [
        crate::ReconciliationPolicy::default(),
        crate::ReconciliationPolicy::Validate {
            rematerialize: true,
        },
        crate::ReconciliationPolicy::TrustState,
    ] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a", b"file");
        let dir = tmp.path().join("a");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("user"), b"unmanaged").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let context = format!("{policy:?}");
        let opts = SyncOptions {
            policy,
            ..Default::default()
        };
        let preview = preview(&repo, &opts);
        let executed = sync(&repo, &opts);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let expected = obstructed(&[("a", Obstruction::Directory)]);
        assert_eq!(preview.unwrap().obstructed, expected, "{context}");
        assert_eq!(executed.unwrap().obstructed, expected, "{context}");
        assert_eq!(std::fs::read(dir.join("user")).unwrap(), b"unmanaged");
    }
}

/// Replacing a large tracked directory with one file converges in one
/// sync, and the preview predicts it.
#[test]
fn a_large_directory_to_file_switch_converges_in_one_sync() {
    const FILES: usize = 10_000;
    let tmp = git_repo();
    let repo = repository(tmp.path());
    let oid = ingest(&repo, &b"nested"[..]).oid;
    let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
    for index in 0..FILES {
        lock.upsert(
            GatPath::parse_canonical(&format!("a/{:02}/f{index:05}", index % 100)).unwrap(),
            oid,
        );
    }
    repo.publish_lock_fixture(&lock).unwrap();
    sync(&repo, &SyncOptions::default()).unwrap();

    untrack(&repo, "a");
    track(&repo, "a", b"file");
    let outcome = previewed_sync(
        &repo,
        &SyncOptions::default(),
        crate::limits::ExecutionLimits::default(),
        "large directory",
    );

    assert!(outcome.is_clean(), "{outcome:?}");
    assert_eq!((outcome.removed, outcome.materialized), (FILES, 1));
    assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"file");
    assert_eq!(materialized_paths(&repo), ["a"]);
}

#[test]
fn preview_tracks_planned_removals_while_waiting_for_a_later_recovery_source() {
    for (old, new) in [("a/b", "a"), ("a", "a/b")] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, old, b"old version");
        track(&repo, "middle", b"unrelated");
        sync(&repo, &SyncOptions::default()).unwrap();

        untrack(&repo, "a");
        untrack(&repo, "middle");
        let desired = track(&repo, new, b"shared");
        track(&repo, "z", b"shared");
        std::fs::write(tmp.path().join("z"), b"shared").unwrap();
        evict(&repo, &desired);
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(1).unwrap();

        let result = previewed_sync(&repo, &SyncOptions::default(), limits, new);
        assert!(result.is_clean(), "{result:?}");
        assert_eq!(result.recovered, 1);
        assert_eq!(std::fs::read(tmp.path().join(new)).unwrap(), b"shared");
    }
}

#[cfg(unix)]
#[test]
fn a_new_managed_link_can_precede_stale_children_in_the_same_checkout() {
    for (policy, limits) in transition_cases() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "symlink");
        track(&repo, "data/item", b"before");
        sync(&repo, &SyncOptions::default()).unwrap();

        let data = tmp.path().join("data");
        std::fs::remove_dir_all(&data).unwrap();
        untrack(&repo, "data");
        track(&repo, "data", b"after");
        let opts = SyncOptions {
            policy,
            ..Default::default()
        };
        let result = previewed_sync(&repo, &opts, limits, "link above missing child");
        assert!(result.is_clean());
        assert_eq!(result.removed, 1);
        assert_eq!(materialized_paths(&repo), ["data"]);
        assert!(data.is_symlink());
        assert_eq!(std::fs::read(data).unwrap(), b"after");
    }
}

#[cfg(unix)]
#[test]
fn scoped_link_checkout_leaves_only_a_ledger_removal_below_it() {
    for policy in both_policies() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "symlink");
        track(&repo, "data/item", b"before");
        sync(&repo, &SyncOptions::default()).unwrap();

        let data = tmp.path().join("data");
        std::fs::remove_dir_all(&data).unwrap();
        untrack(&repo, "data");
        track(&repo, "data", b"after");
        let only_parent = SyncOptions {
            selection: gat_core::selection::Selection::from_scope_patterns(
                gat_core::lexical_path::GatSubpath::Root,
                vec![gat_core::globs::GatGlobPattern::parse("data").unwrap()],
                Vec::new(),
            ),
            ..Default::default()
        };
        sync(&repo, &only_parent).unwrap();
        assert_eq!(materialized_paths(&repo), ["data", "data/item"]);
        let target = std::fs::read_link(&data).unwrap();

        // Even a regular target is untrusted if the ledger doesn't own it.
        let other = tempfile::NamedTempFile::new().unwrap();
        std::fs::remove_file(&data).unwrap();
        std::os::unix::fs::symlink(other.path(), &data).unwrap();
        let opts = SyncOptions {
            policy,
            ..scoped_to("data/item")
        };
        let failure = sync(&repo, &opts).unwrap_err();
        assert!(matches!(
            failure.kind(),
            SyncErrorKind::WorktreePath {
                kind: WorktreePathFailureKind::OutsideRepository,
                ..
            }
        ));
        assert_eq!(materialized_paths(&repo), ["data", "data/item"]);

        std::fs::remove_file(&data).unwrap();
        std::os::unix::fs::symlink(&target, &data).unwrap();
        // Eviction makes the managed link dangle. It still cannot
        // contain a working file, and the child must never be followed.
        let saved = tmp.path().join("evicted");
        std::fs::rename(&target, &saved).unwrap();
        let preview = preview(&repo, &opts).unwrap();
        assert_eq!(preview.removed, 1);
        assert_eq!(materialized_paths(&repo), ["data", "data/item"]);
        std::fs::rename(saved, &target).unwrap();
        let result = previewed_sync(
            &repo,
            &SyncOptions {
                policy,
                ..Default::default()
            },
            crate::limits::ExecutionLimits::tiny(),
            "stale child of managed symlink",
        );
        assert!(result.is_clean());
        assert_eq!(result.removed, 1);
        assert_eq!(materialized_paths(&repo), ["data"]);
        assert_eq!(std::fs::read_link(&data).unwrap(), target);
        assert_eq!(std::fs::read(&data).unwrap(), b"after");
    }
}

#[cfg(unix)]
#[test]
fn a_managed_link_can_give_way_to_a_directory_within_or_across_windows() {
    for (policy, limits) in transition_cases() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "symlink");
        track(&repo, "item", b"before");
        sync(&repo, &SyncOptions::default()).unwrap();
        assert!(tmp.path().join("item").is_symlink());
        untrack(&repo, "item");
        track(&repo, "item-neighbor", b"sibling");
        track(&repo, "item/child", b"after");
        let options = SyncOptions {
            policy,
            ..Default::default()
        };
        let result = previewed_sync(&repo, &options, limits, "link to directory");
        assert!(result.is_clean(), "{result:?}");
        assert_eq!(result.removed, 1);
        assert_eq!(
            std::fs::read(tmp.path().join("item/child")).unwrap(),
            b"after"
        );
        assert_eq!(materialized_paths(&repo), ["item-neighbor", "item/child"]);
    }
}

#[test]
fn interrupted_validation_rechecks_a_retiring_parent_under_either_spelling() {
    for parent in ["item", "Item"] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        let old = track(&repo, "item", b"old");
        sync(&repo, &SyncOptions::default()).unwrap();
        if !tmp.path().join(parent).exists() {
            continue; // Two independent entries on this volume.
        }
        // Stop after opening the checkpoint, before checking the files.
        let cache = repo.resolved_cache_root().unwrap().open_client();
        let store = StateStore::open(repo.layout()).unwrap();
        drop(
            gat_io::WorktreeValidation::begin(
                &cache,
                Some(&store),
                gat_io::RecoveryMode::Publish,
                true,
            )
            .unwrap(),
        );
        drop(store);
        let leaf = tmp.path().join("item");
        edit_preserving_stat(&leaf, b"new");
        untrack(&repo, "item");
        track(&repo, &format!("{parent}/child"), b"child");
        // Keep the ledger cursor open past the first window.
        track(&repo, "z", b"later");
        let result = previewed_sync(
            &repo,
            &SyncOptions::default(),
            crate::limits::ExecutionLimits::for_test(8, 2, 8, 4),
            parent,
        );
        assert_eq!(result.conflicts, [old.path]);
        assert_eq!(result.removed, 0);
        assert_eq!(result.obstructed.len(), 1);
        assert_eq!(std::fs::read(leaf).unwrap(), b"new");
    }
}

#[test]
fn a_retiring_parent_is_recognized_in_either_spelling_order() {
    for strategy in ["copy", "symlink"] {
        for (old, child) in [("Item", "item/child"), ("item", "Item/child")] {
            for (policy, limits) in transition_cases().filter(|(policy, _)| !policy.trusts_state())
            {
                let tmp = git_repo();
                let repo = repository(tmp.path());
                set_strategy(&repo, strategy);
                track(&repo, old, b"before");
                #[cfg(windows)]
                if strategy == "symlink" {
                    let probe = tmp.path().join("probe");
                    if std::os::windows::fs::symlink_file("target", &probe).is_err() {
                        return;
                    }
                    std::fs::remove_file(probe).unwrap();
                }
                sync(&repo, &SyncOptions::default()).unwrap();
                untrack(&repo, old);
                track(&repo, "between", b"sibling");
                track(&repo, child, b"after");
                let options = SyncOptions {
                    policy,
                    ..Default::default()
                };
                let result = previewed_sync(&repo, &options, limits, child);
                assert!(result.is_clean(), "{result:?}");
                assert_eq!((result.removed, result.materialized), (1, 2));
                assert_eq!(std::fs::read(tmp.path().join(child)).unwrap(), b"after");
                let mut paths = ["between", child];
                paths.sort_unstable();
                assert_eq!(materialized_paths(&repo), paths);
            }
        }
    }
}

#[test]
fn removing_one_hard_link_does_not_clear_a_distinct_parent() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "item", b"before");
    sync(&repo, &SyncOptions::default()).unwrap();
    let other = tmp.path().join("Item");
    if other.exists() {
        return; // Cannot create independent names on this volume.
    }
    std::fs::hard_link(tmp.path().join("item"), &other).unwrap();
    untrack(&repo, "item");
    track(&repo, "Item/child", b"after");
    let outcome = previewed_sync(
        &repo,
        &SyncOptions {
            force: true,
            ..Default::default()
        },
        crate::limits::ExecutionLimits::default(),
        "distinct link",
    );
    assert_eq!(
        outcome.obstructed,
        obstructed(&[("Item/child", Obstruction::Ancestor)])
    );
    assert_eq!(outcome.removed, 1);
    assert_eq!(std::fs::read(other).unwrap(), b"before");
    assert!(!tmp.path().join("item").exists());
}

#[test]
fn only_a_selected_forced_removal_can_clear_a_foreign_link() {
    for (policy, limits) in transition_cases() {
        let tmp = git_repo();
        let outside = tempfile::tempdir().unwrap();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "item", b"before");
        sync(&repo, &SyncOptions::default()).unwrap();
        let link = tmp.path().join("item");
        std::fs::remove_file(&link).unwrap();
        let protected = outside.path().join("child");
        std::fs::create_dir(&protected).unwrap();
        std::fs::write(protected.join("keep"), b"outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(outside.path(), &link).is_err() {
            return;
        }
        untrack(&repo, "item");
        track(&repo, "item-neighbor", b"sibling");
        track(&repo, "item/child", b"after");
        if !policy.trusts_state() {
            for dry_run in [true, false] {
                for opts in [
                    SyncOptions::default(),
                    SyncOptions {
                        force: true,
                        ..scoped_to("item/child")
                    },
                ] {
                    assert!(sync_or_preview_with_limits(dry_run, &repo, &opts, limits).is_err());
                    assert!(link.is_symlink());
                }
            }
        }
        let options = SyncOptions {
            policy,
            force: true,
            ..Default::default()
        };
        let result = previewed_sync(&repo, &options, limits, "forced link removal");
        assert!(result.is_clean(), "{result:?}");
        assert_eq!(result.removed, 1);
        assert!(!link.is_symlink());
        assert_eq!(std::fs::read(link.join("child")).unwrap(), b"after");
        assert_eq!(std::fs::read(protected.join("keep")).unwrap(), b"outside");
    }
}

/// A branch switch from file `a` to nested `a/b` converges in one sync.
/// `a-sibling` sorts between `a` and `a/b`, separating the two actions.
#[test]
fn file_to_directory_switch_converges_in_one_sync() {
    for (policy, limits) in transition_cases() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a", b"file");
        track(&repo, "a-sibling", b"sibling");
        sync(&repo, &SyncOptions::default()).unwrap();

        untrack(&repo, "a");
        track(&repo, "a/b", b"nested");
        let opts = SyncOptions {
            policy,
            ..Default::default()
        };
        let context = format!("{policy:?}/{:?}", limits.sync);
        let outcome = previewed_sync(&repo, &opts, limits, &context);

        assert!(outcome.is_clean(), "{context}: {outcome:?}");
        assert_eq!((outcome.removed, outcome.materialized), (1, 1), "{context}");
        assert_eq!(std::fs::read(tmp.path().join("a/b")).unwrap(), b"nested");
        assert_eq!(materialized_paths(&repo), ["a-sibling", "a/b"]);
        assert!(sync(&repo, &SyncOptions::default()).unwrap().did_nothing());
    }
}

/// A branch switch from nested files under `a/` to file `a` converges in
/// one sync: the file waits until the managed removals empty `a/`.
#[test]
fn directory_to_file_switch_converges_in_one_sync() {
    for (policy, limits) in transition_cases() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a/b", b"nested");
        track(&repo, "a/c/d", b"deeper");
        track(&repo, "a-sibling", b"sibling");
        sync(&repo, &SyncOptions::default()).unwrap();

        untrack(&repo, "a");
        track(&repo, "a", b"file");
        let opts = SyncOptions {
            policy,
            ..Default::default()
        };
        let context = format!("{policy:?}/{:?}", limits.sync);
        let outcome = previewed_sync(&repo, &opts, limits, &context);

        assert!(outcome.is_clean(), "{context}: {outcome:?}");
        assert_eq!((outcome.removed, outcome.materialized), (2, 1), "{context}");
        assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"file");
        assert_eq!(materialized_paths(&repo), ["a", "a-sibling"]);
        assert!(sync(&repo, &SyncOptions::default()).unwrap().did_nothing());
    }
}

/// Unmanaged data left in the directory after the managed removals
/// obstructs the desired file, even with force, and preview predicts it.
/// An empty subdirectory no removal touches is unmanaged data too.
#[test]
fn unmanaged_entries_in_a_directory_obstruct_a_desired_file() {
    for (policy, limits) in transition_cases() {
        for force in [false, true] {
            for leftover in ["a/user.txt", "a/c/user.txt", "a/empty/"] {
                let tmp = git_repo();
                let repo = repository(tmp.path());
                track(&repo, "a/b", b"nested");
                track(&repo, "a/c/d", b"deeper");
                sync(&repo, &SyncOptions::default()).unwrap();
                let unmanaged = tmp.path().join(leftover);
                if leftover.ends_with('/') {
                    std::fs::create_dir(&unmanaged).unwrap();
                } else {
                    std::fs::write(&unmanaged, b"user data").unwrap();
                }

                untrack(&repo, "a");
                track(&repo, "a", b"file");
                let opts = SyncOptions {
                    force,
                    policy,
                    ..Default::default()
                };
                let context = format!("{policy:?}/{:?}/force={force}/{leftover}", limits.sync);
                let outcome = previewed_sync(&repo, &opts, limits, &context);

                assert!(outcome.conflicts.is_empty(), "{context}");
                assert_eq!(
                    outcome.obstructed,
                    obstructed(&[("a", Obstruction::Directory)]),
                    "{context}"
                );
                assert!(!outcome.is_clean(), "{context}");
                assert_eq!((outcome.removed, outcome.materialized), (2, 0), "{context}");
                assert!(!tmp.path().join("a/b").exists(), "{context}");
                assert!(unmanaged.exists(), "{context}");
                assert!(materialized_paths(&repo).is_empty(), "{context}");
            }
        }
    }
}

/// Dropping an ancestor that is already gone deletes nothing, so user data
/// that replaced the file still obstructs, in preview as in execution.
#[test]
fn forgetting_an_absent_ancestor_does_not_clear_what_replaced_it() {
    let cases: [(&[&str], &str, Option<Obstruction>); 3] = [
        (&[], "a/b", None),
        (&["a/b/user"], "a/b", Some(Obstruction::Directory)),
        (&["a/b"], "a/b/c", Some(Obstruction::Ancestor)),
    ];
    for (policy, limits) in transition_cases() {
        for (user_files, desired, expected) in cases {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            track(&repo, "a", b"file");
            sync(&repo, &SyncOptions::default()).unwrap();
            std::fs::remove_file(tmp.path().join("a")).unwrap();
            for user_file in user_files {
                let user_file = tmp.path().join(user_file);
                std::fs::create_dir_all(user_file.parent().unwrap()).unwrap();
                std::fs::write(user_file, b"user data").unwrap();
            }

            untrack(&repo, "a");
            track(&repo, desired, b"nested");
            let opts = SyncOptions {
                policy,
                ..Default::default()
            };
            let context = format!("{policy:?}/{:?}/{desired}/{user_files:?}", limits.sync);
            let outcome = previewed_sync(&repo, &opts, limits, &context);

            let expected_obstructed = expected
                .map(|obstruction| obstructed(&[(desired, obstruction)]))
                .unwrap_or_default();
            assert_eq!(outcome.obstructed, expected_obstructed, "{context}");
            assert_eq!(
                outcome.materialized,
                usize::from(expected.is_none()),
                "{context}"
            );
            for user_file in user_files {
                assert_eq!(
                    std::fs::read(tmp.path().join(user_file)).unwrap(),
                    b"user data",
                    "{context}"
                );
            }
        }
    }
}

/// A managed file under the directory that stays as a conflict obstructs
/// the desired file; force removes it, which then clears the directory.
#[test]
fn a_conflicting_managed_file_in_a_directory_obstructs_until_forced() {
    for force in [false, true] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "a/b", b"nested");
        sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::write(tmp.path().join("a/b"), b"local edit").unwrap();

        untrack(&repo, "a");
        track(&repo, "a", b"file");
        let opts = SyncOptions {
            force,
            ..Default::default()
        };
        let context = format!("force={force}");
        let outcome = previewed_sync(
            &repo,
            &opts,
            crate::limits::ExecutionLimits::default(),
            &context,
        );

        if force {
            assert!(outcome.is_clean(), "{context}: {outcome:?}");
            assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"file");
        } else {
            assert_eq!(outcome.conflicts, ["a/b"], "{context}");
            assert_eq!(
                outcome.obstructed,
                obstructed(&[("a", Obstruction::Directory)]),
                "{context}"
            );
            assert_eq!(
                std::fs::read(tmp.path().join("a/b")).unwrap(),
                b"local edit"
            );
        }
    }
}

/// An unmanaged file where a desired path needs a directory obstructs
/// that path and is never replaced, even with force.
#[test]
fn an_unmanaged_file_obstructs_a_desired_nested_path() {
    for (policy, limits) in transition_cases() {
        for force in [false, true] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            std::fs::write(tmp.path().join("a"), b"user data").unwrap();
            track(&repo, "a/b", b"nested");
            track(&repo, "a/c/d", b"deeper");
            let opts = SyncOptions {
                force,
                policy,
                ..Default::default()
            };
            let context = format!("{policy:?}/{:?}/force={force}", limits.sync);
            let outcome = previewed_sync(&repo, &opts, limits, &context);

            assert!(outcome.conflicts.is_empty(), "{context}");
            assert_eq!(
                outcome.obstructed,
                obstructed(&[
                    ("a/b", Obstruction::Ancestor),
                    ("a/c/d", Obstruction::Ancestor),
                ]),
                "{context}"
            );
            assert_eq!(outcome.materialized, 0, "{context}");
            assert_eq!(
                std::fs::read(tmp.path().join("a")).unwrap(),
                b"user data",
                "{context}"
            );
            assert!(materialized_paths(&repo).is_empty(), "{context}");
        }
    }
}

/// A locally modified managed file that would give way to a directory is
/// a conflict and obstructs the nested path; force removes the file, so
/// the nested path is published.
#[test]
fn a_locally_modified_file_obstructs_a_desired_nested_path_until_forced() {
    for force in [false, true] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "a", b"file");
        sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::write(tmp.path().join("a"), b"local edit").unwrap();

        untrack(&repo, "a");
        track(&repo, "a/b", b"nested");
        let opts = SyncOptions {
            force,
            ..Default::default()
        };
        let context = format!("force={force}");
        let outcome = previewed_sync(
            &repo,
            &opts,
            crate::limits::ExecutionLimits::default(),
            &context,
        );

        if force {
            assert!(outcome.is_clean(), "{context}: {outcome:?}");
            assert_eq!(std::fs::read(tmp.path().join("a/b")).unwrap(), b"nested");
            assert_eq!(materialized_paths(&repo), ["a/b"]);
        } else {
            assert_eq!(outcome.conflicts, ["a"]);
            assert_eq!(
                outcome.obstructed,
                obstructed(&[("a/b", Obstruction::Ancestor)])
            );
            assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"local edit");
            assert_eq!(materialized_paths(&repo), ["a"]);
        }
    }
}

/// A removed managed path the user replaced with a directory: the managed
/// file is gone, so both policies, with or without force, reconcile its
/// row away identically and never touch the directory.
#[test]
fn removing_a_managed_path_replaced_by_a_directory_keeps_the_directory() {
    for (policy, limits) in transition_cases() {
        for force in [false, true] {
            for replacement in ["a/user.txt", "a/nested/user.txt"] {
                let tmp = git_repo();
                let repo = repository(tmp.path());
                track(&repo, "a", b"file");
                track(&repo, "kept", b"kept");
                sync(&repo, &SyncOptions::default()).unwrap();
                std::fs::remove_file(tmp.path().join("a")).unwrap();
                let user = tmp.path().join(replacement);
                std::fs::create_dir_all(user.parent().unwrap()).unwrap();
                std::fs::write(&user, b"user data").unwrap();

                untrack(&repo, "a");
                let opts = SyncOptions {
                    force,
                    policy,
                    ..Default::default()
                };
                let context = format!("{policy:?}/{:?}/force={force}/{replacement}", limits.sync);
                let outcome = previewed_sync(&repo, &opts, limits, &context);

                assert!(outcome.is_clean(), "{context}: {outcome:?}");
                assert_eq!(outcome.removed, 1, "{context}");
                assert_eq!(std::fs::read(&user).unwrap(), b"user data", "{context}");
                assert_eq!(materialized_paths(&repo), ["kept"], "{context}");
                assert!(
                    sync(&repo, &opts).unwrap().did_nothing(),
                    "{context}: the row must not linger"
                );
            }
        }
    }
}

/// A removed managed path beneath what is now an unmanaged file is gone
/// too: its row is reconciled away and the file is left in place.
#[test]
fn removing_a_managed_path_beneath_an_unmanaged_file_keeps_the_file() {
    for policy in both_policies() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a/b", b"nested");
        sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::remove_dir_all(tmp.path().join("a")).unwrap();
        std::fs::write(tmp.path().join("a"), b"user data").unwrap();

        untrack(&repo, "a/b");
        let opts = SyncOptions {
            policy,
            ..Default::default()
        };
        let context = format!("{policy:?}");
        let outcome = previewed_sync(
            &repo,
            &opts,
            crate::limits::ExecutionLimits::default(),
            &context,
        );

        assert!(outcome.is_clean(), "{context}: {outcome:?}");
        assert_eq!(outcome.removed, 1, "{context}");
        assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"user data");
        assert!(materialized_paths(&repo).is_empty(), "{context}");
    }
}

/// A dropped managed path beneath what is now an unmanaged file, while the
/// new lock wants a path beneath the dropped one: the dropped row is
/// reconciled away, the new path is obstructed by the file, and preview
/// predicts exactly that, with or without force.
#[test]
fn a_desired_path_beneath_a_dropped_path_under_an_unmanaged_file_is_obstructed() {
    for (policy, limits) in transition_cases() {
        for force in [false, true] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            track(&repo, "x/a", b"managed");
            sync(&repo, &SyncOptions::default()).unwrap();
            std::fs::remove_dir_all(tmp.path().join("x")).unwrap();
            std::fs::write(tmp.path().join("x"), b"user data").unwrap();

            untrack(&repo, "x/a");
            track(&repo, "x/a/b", b"nested");
            let opts = SyncOptions {
                force,
                policy,
                ..Default::default()
            };
            let context = format!("{policy:?}/{:?}/force={force}", limits.sync);
            let outcome = previewed_sync(&repo, &opts, limits, &context);

            assert!(outcome.conflicts.is_empty(), "{context}");
            assert_eq!(
                outcome.obstructed,
                obstructed(&[("x/a/b", Obstruction::Ancestor)]),
                "{context}"
            );
            assert_eq!((outcome.removed, outcome.materialized), (1, 0), "{context}");
            assert_eq!(
                std::fs::read(tmp.path().join("x")).unwrap(),
                b"user data",
                "{context}"
            );
            assert!(materialized_paths(&repo).is_empty(), "{context}");
        }
    }
}

/// Pruning keeps the directory a command runs in, so a file cannot take the
/// place of that directory or of one above it.
#[test]
fn a_file_cannot_replace_the_directory_the_command_runs_in() {
    for (directory, clears) in [("a", false), ("a/b", false), ("other", true)] {
        for limits in [crate::limits::ExecutionLimits::default(), one_row_windows()] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            track(&repo, "a/b/file", b"nested");
            track(&repo, "other/file", b"other");
            sync(&repo, &SyncOptions::default()).unwrap();
            untrack(&repo, "a");
            track(&repo, "a", b"file");
            let repo = crate::Invocation::from_pairs([] as [(&str, &str); 0])
                .unwrap()
                .discover_from(tmp.path().join(directory))
                .unwrap();

            let outcome = previewed_sync(&repo, &SyncOptions::default(), limits, directory);

            let expected: &[_] = if clears {
                &[]
            } else {
                &[("a", Obstruction::Directory)]
            };
            assert_eq!(outcome.obstructed, obstructed(expected), "{directory}");
            assert_eq!(tmp.path().join("a").is_file(), clears, "{directory}");
        }
    }
}
