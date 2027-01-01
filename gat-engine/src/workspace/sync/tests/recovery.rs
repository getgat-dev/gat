//! Rebuilding missing cache objects from working files.

use crate::test_harness::git_repo;
use crate::test_harness::repository;
use crate::workspace::sync::test_fixtures::{
    edit_preserving_stat, evict, materialized_has_proof, materialized_row, preview_with_limits,
    set_strategy, sync, sync_or_preview, sync_or_preview_with_limits, sync_with_limits, track,
};
use crate::workspace::sync::{SyncErrorKind, SyncOptions};
use gat_core::lexical_path::GatPath;
use gat_io::{hash_file_call_count, with_exclusive_hash_file_call_count};

/// A fixed, old mtime distinguishes adoption from recreating a copy,
/// even on filesystems with coarse timestamp resolution.
fn existing_file(path: &std::path::Path, bytes: &[u8]) -> std::time::SystemTime {
    let mut file = std::fs::File::create(path).unwrap();
    std::io::Write::write_all(&mut file, bytes).unwrap();
    let fixed = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    file.set_modified(fixed).unwrap();
    drop(file);
    std::fs::metadata(path).unwrap().modified().unwrap()
}

#[test]
fn trusted_preview_reuses_copy_identities_from_the_mirror() {
    use crate::workspace::sync::test_fixtures::{checkout_lock, ingest, one_row_windows};
    use gat_core::lock::{Entry, Lock};
    use gat_io::state_test_support::snapshot;

    let tmp = git_repo();
    let repo = repository(tmp.path());
    let oid = ingest(&repo, &b"shared"[..]).oid;
    let lock = Lock {
        entries: (0..4096)
            .map(|i| Entry {
                path: GatPath::parse_canonical(&format!("copy-{i:04}")).unwrap(),
                oid,
            })
            .collect(),
    };
    checkout_lock(&repo, &lock);
    let mut store = gat_io::StateStore::open(repo.layout()).unwrap();
    store.refresh_desired_state(repo.layout()).unwrap();
    store.upsert_many(&lock.entries[1..]).unwrap();
    let object = evict(&repo, &lock.entries[0]);
    let last = &lock.entries.last().unwrap().path;
    std::fs::write(tmp.path().join(last.as_str()), b"shared").unwrap();

    let check = || {
        let before = snapshot();
        let result =
            preview_with_limits(&repo, &super::trust_state_opts(), one_row_windows()).unwrap();
        assert!(
            snapshot().statements - before.statements <= 4,
            "no lookup per copy"
        );
        assert!(!object.exists());
        result
    };
    // The only available bytes belong to a clean row, even without a stat proof.
    let missing = check();
    assert_eq!(missing.missing, [(lock.entries[0].path.clone(), oid)]);
    assert_eq!(missing.recovered, 0);

    // Once that last row is dirty, the first window can use its bytes.
    store.remove_exact(std::slice::from_ref(last)).unwrap();
    let recovered = check();
    assert!(recovered.missing.is_empty());
    assert_eq!(recovered.recovered, 1);
    assert_eq!(recovered.materialized, 1);
}

#[test]
fn trusted_clean_sync_leaves_scoped_recovery_evidence_untouched() {
    use crate::workspace::sync::test_fixtures::{ingest, scoped_to};

    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    track(&repo, "a", b"before");
    sync(&repo, &SyncOptions::default()).unwrap();

    // The failed scoped replacement records a pending check. Completing
    // the two paths separately cannot discharge a whole-checkout check.
    let replacement = track(&repo, "a", b"after");
    track(&repo, "b", b"second");
    evict(&repo, &replacement);
    let missing = sync(&repo, &scoped_to("a")).unwrap();
    assert_eq!(missing.missing.len(), 1);
    ingest(&repo, b"after".as_slice());
    let assert_read_only = |options: &SyncOptions| {
        let _blocker =
            gat_io::state_test_support::block_writes(&tmp.path().join(".gat/state/state.sqlite3"));
        let outcome = sync(&repo, options).unwrap();
        assert!(outcome.is_clean() && outcome.did_nothing());
    };
    assert!(sync(&repo, &scoped_to("a")).unwrap().is_clean());
    // The dirty row at b cannot require a checkpoint for a.
    assert_read_only(&SyncOptions {
        selection: scoped_to("a").selection,
        ..super::trust_state_opts()
    });
    assert!(sync(&repo, &scoped_to("b")).unwrap().is_clean());
    assert_read_only(&super::trust_state_opts());
}

#[test]
fn adopt_matching_working_file_with_no_proof_or_a_different_prior_version() {
    for prior in [
        None,
        Some(b"prior".as_slice()),
        Some(b"longer previous version"),
    ] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        if let Some(bytes) = prior {
            track(&repo, "a.bin", bytes);
            sync(&repo, &SyncOptions::default()).unwrap();
        }
        let entry = track(&repo, "a.bin", b"hello");
        let path = tmp.path().join("a.bin");
        let before = existing_file(&path, b"hello");
        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert!(outcome.is_clean());
        assert!(outcome.did_nothing(), "{outcome:?}");
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
        assert_eq!(materialized_row(&repo, "a.bin").unwrap().oid(), entry.oid);
        assert!(materialized_has_proof(&repo, "a.bin"));
        with_exclusive_hash_file_call_count(|| {
            assert!(sync(&repo, &SyncOptions::default()).unwrap().did_nothing());
            assert_eq!(hash_file_call_count(), 0);
        });
    }
}

#[test]
fn cold_recovery_previews_then_adopts_without_rewriting_the_file_or_lock() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    let entry = track(&repo, "a.bin", b"hello");
    let lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
    let object = evict(&repo, &entry);
    let path = tmp.path().join("a.bin");
    let before = existing_file(&path, b"hello");

    for dry_run in [true, false] {
        let outcome = sync_or_preview(dry_run, &repo, &SyncOptions::default()).unwrap();
        assert!(outcome.is_clean(), "{outcome:?}");
        assert_eq!(outcome.recovered, 1);
        assert_eq!((outcome.materialized, outcome.replaced), (0, 0));
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
        assert_eq!(
            gat_io::LockStore::load_repository(repo.layout()).unwrap(),
            lock
        );
        assert_eq!(object.exists(), !dry_run);
        assert_eq!(materialized_has_proof(&repo, "a.bin"), !dry_run);
    }
    assert_eq!(std::fs::read(object).unwrap(), b"hello");
    assert!(sync(&repo, &SyncOptions::default()).unwrap().did_nothing());
}

#[test]
fn preview_lookahead_reads_previous_versions_and_edits_only_once() {
    for edited in [false, true] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "z", b"previous");
        sync(&repo, &SyncOptions::default()).unwrap();
        let desired = track(&repo, "a", b"desired");
        track(&repo, "z", b"desired");
        let object = evict(&repo, &desired);
        let path = tmp.path().join("z");
        if edited {
            std::fs::write(&path, b"local edit").unwrap();
        }
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = reads.clone();
        let _guard = gat_io::cache_race_test_hooks::install(path, move |_| {
            observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::MIN;
        let result = preview_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        assert_eq!(result.conflicts.len(), usize::from(edited));
        assert_eq!(result.missing.len(), if edited { 1 } else { 2 });
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(!object.exists());
    }
}

#[test]
fn a_later_matching_path_supplies_one_missing_object_across_merge_windows() {
    for size in [1, 4] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        let entry = track(&repo, "absent.bin", b"shared");
        for name in ["b.bin", "c.bin", "d.bin"] {
            track(&repo, name, b"shared");
            std::fs::write(tmp.path().join(name), b"shared").unwrap();
        }
        let object = evict(&repo, &entry);
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(size).unwrap();
        for dry_run in [true, false] {
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed = reads.clone();
            let _guard =
                gat_io::cache_race_test_hooks::install(tmp.path().join("b.bin"), move |_| {
                    observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                });
            let outcome =
                sync_or_preview_with_limits(dry_run, &repo, &SyncOptions::default(), limits)
                    .unwrap();
            assert!(outcome.is_clean(), "{outcome:?}");
            assert_eq!((outcome.materialized, outcome.recovered), (1, 1));
            assert_eq!(object.exists(), !dry_run);
            assert_eq!(tmp.path().join("absent.bin").exists(), !dry_run);
            assert_eq!(
                reads.load(std::sync::atomic::Ordering::Relaxed),
                1,
                "the source should be read once per pass even across windows"
            );
        }
        assert_eq!(
            std::fs::read(tmp.path().join("absent.bin")).unwrap(),
            b"shared"
        );
    }
}

#[test]
fn one_proven_copy_supplies_the_whole_object_after_cache_loss() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    let names = ["a", "b", "c", "d"];
    let entries = names.map(|name| track(&repo, name, b"shared"));
    sync(&repo, &SyncOptions::default()).unwrap();
    let object = evict(&repo, &entries[0]);
    std::fs::remove_dir_all(repo.resolved_cache_root().unwrap().display_path()).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let _guards = names.map(|name| {
        let reads = Arc::clone(&reads);
        gat_io::cache_race_test_hooks::install(tmp.path().join(name), move |_| {
            reads.fetch_add(1, Ordering::Relaxed);
        })
    });

    for (window, dry_run) in [(4, true), (1, true), (2, true), (1, false)] {
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(window).unwrap();
        let result =
            sync_or_preview_with_limits(dry_run, &repo, &SyncOptions::default(), limits).unwrap();
        assert!(result.is_clean(), "{result:?}");
        assert_eq!(result.recovered, 1);
        assert_eq!(reads.swap(0, Ordering::Relaxed), 1);
        assert_eq!(object.exists(), !dry_run);
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_proven_copy_does_not_block_a_readable_sibling() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    let entry = track(&repo, "a", b"shared");
    track(&repo, "b", b"shared");
    sync(&repo, &SyncOptions::default()).unwrap();
    let object = evict(&repo, &entry);
    std::fs::remove_dir_all(repo.resolved_cache_root().unwrap().display_path()).unwrap();
    let unreadable = tmp.path().join("a");
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&unreadable).is_ok() {
        return; // A privileged test process can still read this file.
    }
    let worker = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    for dry_run in [true, false] {
        let result = worker
            .install(|| sync_or_preview(dry_run, &repo, &SyncOptions::default()))
            .unwrap();
        assert!(result.is_clean(), "{result:?}");
        assert_eq!(result.recovered, 1);
        assert_eq!(object.exists(), !dry_run);
    }
}

#[test]
fn proven_siblings_leave_a_worker_free_for_independent_recovery() {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    let shared = track(&repo, "a", b"shared");
    track(&repo, "b", b"shared");
    let independent = track(&repo, "z", b"independent");
    sync(&repo, &SyncOptions::default()).unwrap();
    evict(&repo, &shared);
    evict(&repo, &independent);
    std::fs::remove_dir_all(repo.resolved_cache_root().unwrap().display_path()).unwrap();

    // Whichever sibling wins must not tie up the second worker.
    let (ready, wait) = mpsc::channel();
    let wait = Arc::new(Mutex::new(Some(wait)));
    let _copies = ["a", "b"].map(|name| {
        let wait = Arc::clone(&wait);
        gat_io::cache_race_test_hooks::install(tmp.path().join(name), move |path| {
            let Some(first) = wait.lock().unwrap().take() else {
                return;
            };
            first
                .recv_timeout(Duration::from_secs(10))
                .expect("an unrelated object should stage while the first read is pending");
            // Force the deferred sibling to supply the bytes after all.
            edit_preserving_stat(path, b"edited");
        })
    });
    let _independent = gat_io::cache_race_test_hooks::install(tmp.path().join("z"), move |_| {
        ready.send(()).unwrap();
    });
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let outcome = pool
        .install(|| sync(&repo, &SyncOptions::default()))
        .unwrap();
    assert_eq!(outcome.recovered, 2);
    assert!(outcome.missing.is_empty());
    assert_eq!(outcome.conflicts.len(), 1);
    let edit = tmp.path().join(outcome.conflicts[0].as_str());
    assert_eq!(std::fs::read(edit).unwrap(), b"edited");
}

#[test]
fn retrying_an_individual_eviction_does_not_reread_known_conflicts() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let tmp = git_repo();
    let repo = repository(tmp.path());
    set_strategy(&repo, "copy");
    let seed = track(&repo, "z", b"shared");
    sync(&repo, &SyncOptions::default()).unwrap();
    track(&repo, "a", b"shared");
    track(&repo, "b", b"shared");
    evict(&repo, &seed);
    let edited = tmp.path().join("a");
    std::fs::write(&edited, b"edited").unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&reads);
    let _guard = gat_io::cache_race_test_hooks::install(edited, move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
    });
    let result = sync(&repo, &SyncOptions::default()).unwrap();
    assert_eq!(result.conflicts, [GatPath::parse_canonical("a").unwrap()]);
    assert_eq!(result.recovered, 1);
    assert!(result.missing.is_empty());
    assert_eq!(std::fs::read(tmp.path().join("b")).unwrap(), b"shared");
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[test]
fn cancellation_during_sync_recovery_aborts_staging_and_later_windows() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    let entries = ["first", "last"].map(|name| {
        let entry = track(&repo, name, name.as_bytes());
        evict(&repo, &entry);
        std::fs::write(tmp.path().join(name), name).unwrap();
        entry
    });
    let token = repo.cancellation.clone();
    let _first = gat_io::cache_race_test_hooks::install(tmp.path().join("first"), move |_| {
        token.cancel();
    });
    let _last = gat_io::cache_race_test_hooks::install(tmp.path().join("last"), |_| {
        panic!("later window started")
    });
    let mut limits = crate::limits::ExecutionLimits::tiny();
    limits.sync.merge_window = std::num::NonZeroUsize::MIN;
    let error = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap_err();
    assert!(matches!(
        error.kind(),
        SyncErrorKind::MutationAuthority(crate::SyncMutationAuthorityFailureKind::Cancelled)
    ));
    assert_eq!(error.completed().unwrap().recovered, 0);
    let cache = repo.resolved_cache_root().unwrap();
    assert!(
        entries
            .iter()
            .all(|entry| !cache.presence().contains(&entry.oid))
    );
}

#[test]
fn a_warm_copy_can_restore_another_selected_path_after_an_individual_eviction() {
    for (absent, window) in [("a.bin", 1), ("c.bin", 1), ("b.bin", 3)] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        let entry = track(&repo, "a.bin", b"shared");
        track(&repo, "b.bin", b"shared");
        track(&repo, "c.bin", b"shared");
        sync(&repo, &SyncOptions::default()).unwrap();
        let object = evict(&repo, &entry);
        let path = tmp.path().join(absent);
        std::fs::remove_file(&path).unwrap();
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(window).unwrap();

        let selected = gat_core::selection::Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Path(GatPath::parse_canonical(absent).unwrap()),
            vec![],
            vec![],
        );
        let opts = SyncOptions {
            selection: selected,
            ..Default::default()
        };
        for dry_run in [true, false] {
            let scoped = sync_or_preview_with_limits(dry_run, &repo, &opts, limits).unwrap();
            assert_eq!(scoped.missing.len(), 1);
            assert_eq!(scoped.recovered, 0);
            assert!(!object.exists());
            assert!(!path.exists());
        }

        for dry_run in [true, false] {
            let before = gat_io::worktree_test_support::status_probes();
            let result =
                sync_or_preview_with_limits(dry_run, &repo, &SyncOptions::default(), limits)
                    .unwrap();
            assert!(result.is_clean(), "{result:?}");
            assert_eq!((result.recovered, result.materialized), (1, 1));
            assert_eq!(
                gat_io::worktree_test_support::status_probes() - before,
                4 + usize::from(!dry_run),
                "three path checks, one source and only the executing retry revalidates the destination"
            );
            assert_eq!(object.exists(), !dry_run);
            assert_eq!(path.exists(), !dry_run);
        }
        assert_eq!(std::fs::read(path).unwrap(), b"shared");
    }
}

#[test]
fn only_a_destination_that_needs_bytes_triggers_alternate_recovery() {
    for (force, absent) in [(false, false), (true, false), (false, true)] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        let edited = track(&repo, "a", b"shared");
        track(&repo, "z", b"shared");
        if absent {
            track(&repo, "b", b"shared");
        }
        sync(&repo, &SyncOptions::default()).unwrap();
        let object = evict(&repo, &edited);
        std::fs::write(tmp.path().join("a"), b"local edit").unwrap();
        if absent {
            std::fs::remove_file(tmp.path().join("b")).unwrap();
        }
        let needed = force || absent;
        let _guard = gat_io::cache_race_test_hooks::install(tmp.path().join("z"), move |_| {
            assert!(
                needed,
                "a protected edit must not cause another copy to be read"
            );
        });
        for dry_run in [true, false] {
            let outcome = sync_or_preview(
                dry_run,
                &repo,
                &SyncOptions {
                    force,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(outcome.recovered, usize::from(needed));
            assert_eq!(outcome.conflicts.len(), usize::from(!force));
            assert_eq!(outcome.replaced, usize::from(force));
            assert_eq!(outcome.materialized, usize::from(absent));
            assert!(outcome.missing.is_empty());
            assert_eq!(object.exists(), needed && !dry_run);
        }
    }
}

#[test]
fn recovery_never_publishes_an_edit_even_under_force() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    let entry = track(&repo, "a.bin", b"hello");
    let object = evict(&repo, &entry);
    let path = tmp.path().join("a.bin");
    std::fs::write(&path, b"edits").unwrap();
    for force in [false, true] {
        let outcome = sync(
            &repo,
            &SyncOptions {
                force,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(outcome.recovered, 0);
        assert_eq!(outcome.conflicts.len(), usize::from(!force));
        assert_eq!(outcome.missing.len(), usize::from(force));
        assert_eq!(std::fs::read(&path).unwrap(), b"edits");
        assert!(!object.exists());
        let actual = gat_core::oid::Oid::from_bytes(*blake3::hash(b"edits").as_bytes());
        assert!(
            !repo
                .resolved_cache_root()
                .unwrap()
                .object_path_for_test(&actual)
                .exists()
        );
        assert!(materialized_row(&repo, "a.bin").is_none());
    }
}

#[test]
fn cold_adoption_does_not_replace_an_obstructed_cache_entry() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    let entry = track(&repo, "a.bin", b"hello");
    let object = evict(&repo, &entry);
    std::fs::create_dir(&object).unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"hello").unwrap();

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();
    assert_eq!(outcome.corrupted, [(entry.path, entry.oid)]);
    assert_eq!(outcome.recovered, 0);
    assert!(object.is_dir());
    assert!(materialized_row(&repo, "a.bin").is_none());
}

#[cfg(unix)]
#[test]
fn a_symlink_to_matching_bytes_is_never_a_recovery_source() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    let entry = track(&repo, "a.bin", b"hello");
    let object = evict(&repo, &entry);
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("unmanaged");
    std::fs::write(&target, b"hello").unwrap();
    std::os::unix::fs::symlink(&target, tmp.path().join("a.bin")).unwrap();

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();
    assert_eq!(outcome.conflicts, [entry.path]);
    assert_eq!(outcome.recovered, 0);
    assert!(!object.exists());
    assert_eq!(
        std::fs::read_link(tmp.path().join("a.bin")).unwrap(),
        target
    );
}
