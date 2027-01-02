//! Renames and scopes that spell one physical path differently.

use crate::test_harness::git_repo;
use crate::test_harness::repository;
use crate::workspace::sync::SyncOptions;
use crate::workspace::sync::test_fixtures::{
    evict, ingest, materialized_paths, previewed_sync, scoped_to, set_strategy, sync, track,
    untrack,
};

#[cfg(unix)]
#[test]
fn retiring_a_directory_does_not_descend_into_an_unselected_spelling() {
    use std::os::unix::fs::PermissionsExt as _;
    if !test_support_git::permission_denial_is_enforced() {
        return;
    }
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "Dir/nested/file", b"managed");
    sync(&repo, &SyncOptions::default()).unwrap();
    let unrelated = tmp.path().join("dir");
    if unrelated.exists() {
        return;
    }
    untrack(&repo, "Dir/nested/file");
    track(&repo, "dir/nested/file", b"managed");
    std::fs::create_dir(&unrelated).unwrap();
    std::fs::set_permissions(&unrelated, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = sync(&repo, &scoped_to("Dir"));
    std::fs::set_permissions(&unrelated, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(result.unwrap().removed, 1);
    assert!(!tmp.path().join("Dir/nested/file").exists());
}

#[cfg(unix)]
#[test]
fn a_distinct_unselected_symlink_cannot_block_a_removal() {
    let tmp = git_repo();
    let outside = tempfile::tempdir().unwrap();
    let repo = repository(tmp.path());
    track(&repo, "Dir/file", b"managed");
    sync(&repo, &SyncOptions::default()).unwrap();
    if tmp.path().join("dir").exists() {
        return; // Cannot create independent directories on this volume.
    }
    untrack(&repo, "Dir/file");
    track(&repo, "dir/file", b"managed");
    std::fs::write(outside.path().join("file"), b"outside").unwrap();
    std::os::unix::fs::symlink(outside.path(), tmp.path().join("dir")).unwrap();

    let result = sync(&repo, &scoped_to("Dir")).unwrap();
    assert!(result.is_clean());
    assert_eq!(result.removed, 1);
    assert!(!tmp.path().join("Dir/file").exists());
    assert_eq!(
        std::fs::read(outside.path().join("file")).unwrap(),
        b"outside"
    );
}

#[cfg(unix)]
#[test]
fn a_link_with_a_trailing_separator_is_not_a_managed_cache_link() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    let entry = track(&repo, "link", b"managed");
    let mut target = repo
        .resolved_cache_root()
        .unwrap()
        .object_path_for_test(&entry.oid);
    target.push("");
    let dest = tmp.path().join("link");
    std::os::unix::fs::symlink(&target, &dest).unwrap();
    let result = sync(&repo, &SyncOptions::default()).unwrap();
    assert_eq!(result.conflicts, [entry.path]);
    assert!(materialized_paths(&repo).is_empty());
    assert_eq!(
        std::fs::read_link(dest).unwrap().as_os_str(),
        target.as_os_str()
    );
}

#[test]
fn case_only_renames_preserve_the_desired_file_in_either_merge_order() {
    for (old, new) in [
        ("Model.bin", "model.bin"),
        ("model.bin", "Model.bin"),
        ("MÖDEL.bin", "mödel.bin"),
        ("AΣ1.bin", "aσ1.bin"),
        ("οσ", "ΟΣ"),
    ] {
        for (window, rematerialize) in [(1, false), (4, false), (4, true)] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            track(&repo, old, b"model");
            sync(&repo, &SyncOptions::default()).unwrap();
            untrack(&repo, old);
            track(&repo, new, b"model");
            let mut limits = crate::limits::ExecutionLimits::tiny();
            limits.sync.merge_window = std::num::NonZeroUsize::new(window).unwrap();
            let options = SyncOptions {
                policy: crate::ReconciliationPolicy::Validate { rematerialize },
                ..Default::default()
            };
            let result = previewed_sync(&repo, &options, limits, new);

            assert!(result.is_clean(), "{result:?}");
            assert_eq!(result.removed, 1);
            assert_eq!(std::fs::read(tmp.path().join(new)).unwrap(), b"model");
            if new.is_ascii() {
                assert!(
                    std::fs::read_dir(tmp.path())
                        .unwrap()
                        .any(|entry| entry.unwrap().file_name() == new)
                );
            }
            assert_eq!(materialized_paths(&repo), [new]);
            assert!(sync(&repo, &SyncOptions::default()).unwrap().did_nothing());
        }
    }
}

#[test]
fn retiring_a_duplicate_spelling_keeps_an_already_materialized_owner() {
    for (old, new) in [("Model.bin", "model.bin"), ("model.bin", "Model.bin")] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, old, b"model");
        sync(&repo, &SyncOptions::default()).unwrap();
        track(&repo, new, b"model");
        sync(&repo, &SyncOptions::default()).unwrap();
        assert_eq!(materialized_paths(&repo).len(), 2);

        untrack(&repo, old);
        let options = SyncOptions::default();
        let result = previewed_sync(&repo, &options, Default::default(), new);
        assert_eq!(result.removed, 1);
        assert_eq!(materialized_paths(&repo), [new]);
        assert!(
            std::fs::read_dir(tmp.path())
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == new)
        );
        assert_eq!(std::fs::read(tmp.path().join(new)).unwrap(), b"model");
        assert!(sync(&repo, &options).unwrap().did_nothing());
    }
}

#[test]
fn case_only_renames_can_change_content_in_either_merge_order() {
    for (old, new) in [("Model.bin", "model.bin"), ("model.bin", "Model.bin")] {
        for window in [1, 4] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            track(&repo, old, b"managed");
            sync(&repo, &SyncOptions::default()).unwrap();
            untrack(&repo, old);
            track(&repo, new, b"replacement");
            let mut limits = crate::limits::ExecutionLimits::tiny();
            limits.sync.merge_window = std::num::NonZeroUsize::new(window).unwrap();
            let result = previewed_sync(&repo, &SyncOptions::default(), limits, new);
            assert!(result.is_clean(), "{result:?}");
            assert_eq!(std::fs::read(tmp.path().join(new)).unwrap(), b"replacement");
            assert_eq!(materialized_paths(&repo), [new]);
            assert!(sync(&repo, &SyncOptions::default()).unwrap().did_nothing());
        }
    }
}

#[test]
fn case_only_renames_adopt_edits_matching_the_new_content() {
    for (old, new) in [("Model", "model"), ("model", "Model")] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, old, b"managed");
        sync(&repo, &SyncOptions::default()).unwrap();
        if !tmp.path().join(new).exists() {
            continue;
        }
        untrack(&repo, old);
        track(&repo, new, b"replacement");
        std::fs::write(tmp.path().join(old), b"replacement").unwrap();

        let result = previewed_sync(&repo, &SyncOptions::default(), Default::default(), new);
        assert!(result.is_clean(), "{result:?}");
        assert_eq!(materialized_paths(&repo), [new]);
        assert!(
            std::fs::read_dir(tmp.path())
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == new)
        );
    }
}

#[test]
fn case_only_renames_converge_when_the_user_restores_the_managed_bytes() {
    for (old, new) in [("Model", "model"), ("model", "Model")] {
        for content in [b"managed".as_slice(), b"replacement"] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            let prior = track(&repo, old, b"managed");
            sync(&repo, &SyncOptions::default()).unwrap();
            let alias = tmp.path().join(new).exists();
            untrack(&repo, old);
            let desired = track(&repo, new, content);
            let file = tmp.path().join(old);
            std::fs::write(&file, b"local edit").unwrap();
            let opts = SyncOptions::default();
            let result = previewed_sync(&repo, &opts, crate::limits::ExecutionLimits::tiny(), new);
            assert_eq!(
                result.conflicts,
                [if alias { desired.path } else { prior.path }]
            );
            assert_eq!(std::fs::read(&file).unwrap(), b"local edit");
            assert_eq!(result.removed, 0);
            if alias {
                assert_eq!(materialized_paths(&repo), [old]);
            }
            std::fs::write(&file, b"managed").unwrap();
            let retry = previewed_sync(&repo, &opts, Default::default(), new);
            assert!(retry.is_clean(), "{retry:?}");
            assert_eq!(retry.removed, 1);
            assert_eq!(std::fs::read(tmp.path().join(new)).unwrap(), content);
            assert_eq!(materialized_paths(&repo), [new]);
            assert!(
                std::fs::read_dir(tmp.path())
                    .unwrap()
                    .any(|entry| entry.unwrap().file_name() == new)
            );
        }
    }
}

#[test]
fn case_only_renames_do_not_transfer_a_disproved_stat_to_the_new_owner() {
    for (old, new) in [("Model", "model"), ("model", "Model")] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, old, b"old");
        sync(&repo, &SyncOptions::default()).unwrap();
        let file = tmp.path().join(new);
        if !file.exists() {
            // Both names must identify the same directory entry.
            continue;
        }
        untrack(&repo, old);
        let desired = track(&repo, new, b"replacement");
        crate::workspace::sync::test_fixtures::edit_preserving_stat(&file, b"new");
        for _ in 0..2 {
            let outcome = sync(&repo, &SyncOptions::default()).unwrap();
            assert_eq!(outcome.conflicts, std::slice::from_ref(&desired.path));
            assert_eq!(std::fs::read(&file).unwrap(), b"new");
        }
    }
}

#[test]
fn case_only_directory_renames_include_every_managed_child_across_windows() {
    for (old, new) in [("data", "Data"), ("Data", "data")] {
        for rematerialize in [false, true] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            let children = ["a", "b", "nested/c", "nested/d"];
            for child in children {
                track(&repo, &format!("{old}/{child}"), child.as_bytes());
            }
            sync(&repo, &SyncOptions::default()).unwrap();
            for child in children {
                untrack(&repo, &format!("{old}/{child}"));
                track(&repo, &format!("{new}/{child}"), child.as_bytes());
            }
            let options = SyncOptions {
                policy: crate::ReconciliationPolicy::Validate { rematerialize },
                ..Default::default()
            };
            let mut limits = crate::limits::ExecutionLimits::tiny();
            limits.sync.merge_window = std::num::NonZeroUsize::MIN;
            let outcome = previewed_sync(&repo, &options, limits, new);
            assert!(outcome.is_clean(), "{outcome:?}");
            let names: Vec<_> = std::fs::read_dir(tmp.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert!(names.iter().any(|name| name == new), "{names:?}");
            assert!(names.iter().all(|name| name != old), "{names:?}");
            for child in children {
                assert_eq!(
                    std::fs::read(tmp.path().join(new).join(child)).unwrap(),
                    child.as_bytes()
                );
            }
            assert_eq!(
                materialized_paths(&repo),
                children.map(|child| format!("{new}/{child}"))
            );
            assert!(sync(&repo, &SyncOptions::default()).unwrap().did_nothing());
        }
    }
}

#[test]
fn an_unselected_sibling_keeps_the_physical_parent_spelling() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    for child in ["a", "b"] {
        track(&repo, &format!("data/{child}"), child.as_bytes());
    }
    sync(&repo, &SyncOptions::default()).unwrap();
    for child in ["a", "b"] {
        untrack(&repo, &format!("data/{child}"));
        track(&repo, &format!("Data/{child}"), child.as_bytes());
    }
    let result = previewed_sync(&repo, &scoped_to("Data/a"), Default::default(), "Data/a");
    assert!(result.is_clean(), "{result:?}");
    assert!(
        std::fs::read_dir(tmp.path())
            .unwrap()
            .any(|item| item.unwrap().file_name() == "data")
    );
    assert_eq!(std::fs::read(tmp.path().join("data/b")).unwrap(), b"b");

    let result = sync(&repo, &SyncOptions::default()).unwrap();
    assert!(result.is_clean(), "{result:?}");
    assert!(
        std::fs::read_dir(tmp.path())
            .unwrap()
            .all(|item| item.unwrap().file_name() != "data")
    );
}

#[test]
fn a_directory_spelling_change_includes_newly_placed_siblings() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    for child in ["a", "b"] {
        track(&repo, &format!("models/{child}"), child.as_bytes());
    }
    sync(&repo, &SyncOptions::default()).unwrap();
    untrack(&repo, "models/a");
    untrack(&repo, "models/b");
    track(&repo, "Models/a", b"a");
    track(&repo, "Models/nested/z", b"b");
    let result = sync(&repo, &SyncOptions::default()).unwrap();
    assert!(result.is_clean(), "{result:?}");
    assert!(
        std::fs::read_dir(tmp.path())
            .unwrap()
            .all(|item| item.unwrap().file_name() != "models")
    );
    assert_eq!(
        std::fs::read(tmp.path().join("Models/nested/z")).unwrap(),
        b"b"
    );
}

#[test]
fn scoped_rename_normalizes_only_the_exclusive_directory_chain() {
    for shared in [false, true] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        let old = "Data/Files/item";
        let new = "data/files/item";
        track(&repo, old, b"item");
        sync(&repo, &SyncOptions::default()).unwrap();
        if !tmp.path().join(new).exists() {
            continue;
        }
        if shared {
            std::fs::write(tmp.path().join("Data/local"), b"keep").unwrap();
        }
        untrack(&repo, old);
        track(&repo, new, b"item");
        let result = previewed_sync(&repo, &scoped_to(new), Default::default(), new);
        assert!(result.is_clean(), "{result:?}");
        assert_eq!(materialized_paths(&repo), [new]);
        let listed = |dir: &str, name: &str| {
            std::fs::read_dir(tmp.path().join(dir))
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == name)
        };
        assert!(listed("data", "files"));
        assert!(listed("", if shared { "Data" } else { "data" }));
        assert_eq!(std::fs::read(tmp.path().join(new)).unwrap(), b"item");
        if shared {
            assert_eq!(
                std::fs::read(tmp.path().join("Data/local")).unwrap(),
                b"keep"
            );
        }
    }
}

#[test]
fn scoped_rename_gives_the_physical_file_one_owner() {
    for adopt in [false, true] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "Model.bin", b"original");
        sync(&repo, &SyncOptions::default()).unwrap();
        let file = tmp.path().join("model.bin");
        let alias = file.exists();
        untrack(&repo, "Model.bin");
        let wanted = track(&repo, "model.bin", b"new");
        if adopt {
            std::fs::write(&file, b"new").unwrap();
        }
        let scoped = scoped_to("model.bin");
        let result = previewed_sync(&repo, &scoped, Default::default(), "scoped rename");
        assert!(result.is_clean(), "{result:?}");
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        if alias {
            assert_eq!(materialized_paths(&repo), ["model.bin"]);
            assert!(
                std::fs::read_dir(tmp.path())
                    .unwrap()
                    .any(|entry| entry.unwrap().file_name() == "model.bin")
            );
        } else {
            assert_eq!(materialized_paths(&repo), ["Model.bin", "model.bin"]);
        }

        // These bytes match the retired name's identity, but are a
        // local edit to the current file. No other row can delete it.
        std::fs::write(&file, b"original").unwrap();
        untrack(&repo, "model.bin");
        let result = previewed_sync(&repo, &SyncOptions::default(), Default::default(), "edited");
        assert_eq!(result.conflicts, [wanted.path]);
        assert_eq!(std::fs::read(&file).unwrap(), b"original");
        assert_eq!(materialized_paths(&repo), ["model.bin"]);
    }
}

#[test]
fn case_only_renames_keep_the_prior_identity_until_replacement_is_available() {
    for scoped in [false, true] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "Model.bin", b"managed");
        sync(&repo, &SyncOptions::default()).unwrap();
        untrack(&repo, "Model.bin");
        let wanted = track(&repo, "model.bin", b"replacement");
        evict(&repo, &wanted);
        let options = if scoped {
            scoped_to("Model.bin")
        } else {
            SyncOptions::default()
        };
        let first = previewed_sync(&repo, &options, Default::default(), "missing object");
        assert!(first.conflicts.is_empty());
        assert_eq!(first.missing.is_empty(), scoped);
        ingest(&repo, b"replacement".as_slice());
        let second = sync(&repo, &SyncOptions::default()).unwrap();
        assert!(second.is_clean(), "{second:?}");
        assert_eq!(
            std::fs::read(tmp.path().join("model.bin")).unwrap(),
            b"replacement"
        );
        assert_eq!(materialized_paths(&repo), ["model.bin"]);
    }
}

#[test]
fn a_folded_spelling_collision_never_replaces_a_distinct_local_edit() {
    for (old, physical, desired) in [
        ("Straße.bin", "STRASSE.bin", "strasse.bin"),
        ("café.bin", "CAFE\u{301}.bin", "cafe\u{301}.bin"),
    ] {
        for scoped in [false, true] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            track(&repo, old, b"managed");
            sync(&repo, &SyncOptions::default()).unwrap();
            if tmp.path().join(physical).exists() || tmp.path().join(desired).exists() {
                continue; // This volume cannot distinguish the two files.
            }
            std::fs::write(tmp.path().join(physical), b"local edit").unwrap();
            // On a case-sensitive filesystem the desired name is a
            // third independent entry. Exercise the collision there too.
            if !tmp.path().join(desired).exists() {
                std::fs::write(tmp.path().join(desired), b"local edit").unwrap();
            }
            untrack(&repo, old);
            let wanted = track(&repo, desired, b"managed");
            let options = if scoped {
                scoped_to(old)
            } else {
                SyncOptions::default()
            };
            let result = previewed_sync(&repo, &options, Default::default(), desired);
            if scoped {
                assert!(result.is_clean(), "{result:?}");
            } else {
                assert_eq!(result.conflicts, [wanted.path]);
            }
            assert_eq!(
                std::fs::read(tmp.path().join(physical)).unwrap(),
                b"local edit"
            );
            assert_eq!(
                std::fs::read(tmp.path().join(desired)).unwrap(),
                b"local edit"
            );
        }
    }
}

#[test]
fn distinct_hardlinks_differing_only_in_case_are_not_aliases() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "Model.bin", b"model");
    sync(&repo, &SyncOptions::default()).unwrap();
    let old = tmp.path().join("Model.bin");
    let new = tmp.path().join("model.bin");
    if new.exists() {
        return; // Cannot create two distinct names on this volume.
    }
    std::fs::hard_link(&old, &new).unwrap();
    untrack(&repo, "Model.bin");
    track(&repo, "model.bin", b"model");

    assert!(sync(&repo, &SyncOptions::default()).unwrap().is_clean());
    assert!(!old.exists());
    assert_eq!(std::fs::read(new).unwrap(), b"model");
    assert_eq!(materialized_paths(&repo), ["model.bin"]);
}
