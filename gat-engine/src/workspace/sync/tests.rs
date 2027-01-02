//! End-to-end behavior of local reconciliation.

mod checkout;
mod pruning;
mod recovery;
mod rematerialize;
mod spelling;
mod transitions;

use super::plan::plan;
use super::*;
use crate::repository_mutation::load_materialized_for_test;
use crate::test_harness::git_repo;
use crate::test_harness::repository;
#[cfg(unix)]
use crate::workspace::sync::test_fixtures::sync_in_session;
use crate::workspace::sync::test_fixtures::{
    preview, sync, sync_or_preview, sync_with_limits, track,
};

fn trust_state_opts() -> SyncOptions {
    SyncOptions {
        policy: ReconciliationPolicy::TrustState,
        ..Default::default()
    }
}

#[test]
fn preview_rejects_git_directory_rows_outside_the_selection() {
    use gat_core::globs::GatGlobPattern;
    use gat_core::lexical_path::GatSubpath;
    use gat_core::lock::{LockShardId, LockShardLevels};
    use gat_core::selection::Selection;

    let forbidden = "vendor/.GiT/config";
    for levels in [LockShardLevels::FLAT, LockShardLevels::new(2).unwrap()] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        // The flat lock has no mirror. In the sharded case the mirror
        // still describes the selected shard after a checkout adds another.
        if !levels.is_flat() {
            let mut cfg = repo.load_config().unwrap();
            cfg.lock.shard_levels = Some(levels);
            repo.write_config_fixture(&cfg).unwrap();
            let selected = track(&repo, "other/file", b"first");
            sync(&repo, &SyncOptions::default()).unwrap();
            assert_ne!(
                LockShardId::for_path(&selected.path, levels),
                LockShardId::for_path(&GatPath::parse_canonical(forbidden).unwrap(), levels)
            );
        }
        track(&repo, forbidden, b"forbidden");

        for selection in [
            Selection::from_scope_patterns(GatSubpath::normalize("other").unwrap(), vec![], vec![]),
            Selection::from_scope_patterns(
                GatSubpath::Root,
                vec![],
                vec![GatGlobPattern::parse("vendor/**").unwrap()],
            ),
        ] {
            let opts = SyncOptions {
                selection,
                ..Default::default()
            };
            let error = preview(&repo, &opts).unwrap_err();
            assert!(matches!(
                error.kind(),
                SyncErrorKind::WorktreePath {
                    kind: WorktreePathFailureKind::InfrastructurePath,
                    path,
                } if path == forbidden
            ));
        }
    }
}

#[test]
fn preview_owns_only_selected_entries_while_gitignore_sees_every_path() {
    use gat_core::lexical_path::GatSubpath;
    use gat_core::lock::{Entry, Lock, LockShardLevels, test_probes};
    use gat_core::selection::Selection;

    for depth in [0, 1, 2] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let oid = test_fixtures::ingest(&repo, &b"cached"[..]).oid;
        let lock = Lock {
            entries: ["a.bin", "data/a\t.bin", "data/b.bin", "z.bin"]
                .map(|path| Entry {
                    path: GatPath::parse_canonical(path).unwrap(),
                    oid,
                })
                .into(),
        };
        gat_io::lock_test_support::write_lock_externally(
            repo.layout(),
            &lock,
            LockShardLevels::new(depth).unwrap(),
        )
        .unwrap();

        for (scope, count) in [("none", 0), ("a.bin", 1), ("data", 2)] {
            let selection = Selection::from_scope_patterns(
                GatSubpath::normalize(scope).unwrap(),
                vec![],
                vec![],
            );
            let before = test_probes::owned_entries();
            let outcome = preview(
                &repo,
                &SyncOptions {
                    selection,
                    ..trust_state_opts()
                },
            )
            .unwrap();
            assert_eq!(outcome.materialized, count);
            assert_eq!(test_probes::owned_entries() - before, count);
            assert_eq!(outcome.gitignore.unwrap().count, lock.entries.len());
        }
    }
}

/// `gat sync --dry-run` on a repo that has never been
/// synced yet must never create the materialized-state `SQLite`
/// database as a side effect of merely
/// planning. A materialize/replace/remove/conflict-capable plan is
/// still produced correctly against the implicit "nothing
/// materialized yet" state.
#[test]
fn sync_dry_run_never_creates_the_materialized_state_database() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");

    let outcome = preview(
        &repo,
        &SyncOptions {
            policy: ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(outcome.dry_run);
    assert!(
        !tmp.path().join(".gat/state/state.sqlite3").exists(),
        "--dry-run must never create the materialized-state database"
    );
    assert!(
        !tmp.path().join("a.bin").exists(),
        "--dry-run must never materialize a file"
    );
}

/// A pre-existing materialized-state database (from an earlier
/// non-dry-run sync) is read but never mutated by a later `--dry-run`
/// sync: reconciling a second change under `--dry-run` reports it
/// without persisting anything.
#[test]
fn sync_dry_run_reads_but_never_mutates_an_existing_materialized_state_database() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &trust_state_opts()).unwrap();
    let database = tmp.path().join(".gat/state/state.sqlite3");
    assert!(database.exists());
    let db_bytes_before = std::fs::read(&database).unwrap();

    track(&repo, "b.bin", b"world");
    let outcome = preview(
        &repo,
        &SyncOptions {
            policy: ReconciliationPolicy::TrustState,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(outcome.dry_run);
    assert!(
        !tmp.path().join("b.bin").exists(),
        "--dry-run must never materialize a new file"
    );
    let db_bytes_after = std::fs::read(database).unwrap();
    assert_eq!(
        db_bytes_before, db_bytes_after,
        "--dry-run must never write to an existing materialized-state database"
    );
}

#[test]
fn repeated_sync_is_a_no_op() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &trust_state_opts()).unwrap();

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert!(outcome.did_nothing());
}

/// A warm validated sync streams desired rows from the refreshed mirror
/// and must not read `gat.lock` content.
#[test]
fn warm_validated_sync_does_not_read_gat_lock_content() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    // The flat shard's post-write proof describes exactly the bytes
    // just written, so it's immediately reusable -- no separate
    // settling sync is needed before this stat-only check.
    let access =
        crate::test_harness::observe_lock_shard_content_access(&tmp.path().join("gat.lock"));

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert!(outcome.did_nothing());
    assert_eq!(access.count(), 0, "a warm sync must not read gat.lock");
}

#[test]
fn a_preview_reuses_the_mirror_only_while_it_matches_the_checkout() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"first");
    sync(&repo, &SyncOptions::default()).unwrap();

    let path = tmp.path().join("gat.lock");
    let reads = crate::test_harness::observe_lock_shard_content_access(&path);
    for opts in [SyncOptions::default(), trust_state_opts()] {
        assert!(preview(&repo, &opts).unwrap().did_nothing());
    }
    assert_eq!(reads.count(), 0);

    // A Git checkout changes the desired rows without updating the ledger.
    // Repeated previews must neither use nor repair the stale mirror.
    track(&repo, "b.bin", b"second");
    let before = reads.count();
    for opts in [SyncOptions::default(), trust_state_opts()] {
        let result = preview(&repo, &opts).unwrap();
        assert_eq!(result.materialized, 1);
        assert_eq!(result.gitignore.unwrap().count, 2);
    }
    assert_eq!(reads.count() - before, 2);
    assert!(!tmp.path().join("b.bin").exists());
    std::fs::write(path, b"invalid lock\n").unwrap();
    assert!(preview(&repo, &trust_state_opts()).is_err());
}

#[test]
fn a_preview_checks_the_managed_block_without_writing_a_new_proof() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"first");
    sync(&repo, &SyncOptions::default()).unwrap();
    let path = tmp.path().join(".gitignore");
    let contents = std::fs::read_to_string(&path).unwrap();
    let reads = gat_io::gitignore_test_support::content_read_count;
    let before = reads();
    let check = || {
        preview(&repo, &trust_state_opts())
            .unwrap()
            .gitignore
            .unwrap()
    };
    assert!(!check().changed);
    assert_eq!(reads(), before);

    // A different file with the same block forces a coherent read. A
    // mutating sync would record the new evidence after the first read.
    let updated = format!("# local rule\n{contents}");
    std::fs::write(&path, &updated).unwrap();
    for n in 1..=2 {
        assert!(!check().changed);
        assert_eq!(reads() - before, n);
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);

    std::fs::write(&path, "# no managed block\n").unwrap();
    assert!(check().changed);
    assert_eq!(reads() - before, 3);
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "# no managed block\n"
    );
}

/// A warm validated sync must confirm `.gitignore` from its stat
/// proof alone.
#[test]
fn warm_validated_sync_does_not_read_gitignore_content() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    let gitignore_path = tmp.path().join(".gitignore");
    assert!(
        gitignore_path.is_file(),
        "the first sync must have written a gat-managed block"
    );

    // The first sync's post-write proof describes exactly the bytes
    // just written, so it's immediately reusable -- no separate
    // settling sync is needed before a truly stat-only tier-1 hit.
    let reads_before = gat_io::gitignore_test_support::content_read_count();

    let outcome = sync(&repo, &SyncOptions::default()).unwrap();

    assert_eq!(
        gat_io::gitignore_test_support::content_read_count(),
        reads_before,
        "a warm sync must not read `.gitignore`"
    );
    assert!(outcome.did_nothing());
    assert!(
        outcome
            .gitignore
            .is_some_and(|gitignore| !gitignore.changed),
        "a warm default sync must confirm the managed block unchanged via tier 1, \
         the same zero-read fast path trusted state uses"
    );
}

#[test]
fn every_selected_path_is_checked_by_default() {
    assert!(!SyncOptions::default().policy.trusts_state());
}

/// While `gat system repair state`'s validation-required flag is set
/// in the materialized-state database, `ReconciliationPolicy::TrustState` must
/// be transparently downgraded to `ReconciliationPolicy::Validate` (see
/// `sync_from_snapshot`) rather than trusting a materialized ledger
/// gat itself just admitted it can't vouch for -- a locally modified
/// file must surface as a conflict, not be silently left
/// alone/overwritten by the trust-state fast path.
#[test]
fn trust_state_is_downgraded_to_validate_while_validation_required_is_set() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"local edit").unwrap();
    StateStore::open(repo.layout())
        .unwrap()
        .set_validation_required(true)
        .unwrap();

    let planned = plan(
        &repo,
        &gat_core::selection::Selection::root(),
        ReconciliationPolicy::TrustState,
    )
    .unwrap();
    assert!(
        matches!(
            planned.actions.as_slice(),
            [SyncAction::Unresolved(Unresolved::Conflict(_))]
        ),
        "standalone planning must also honor the rebuilt-ledger flag"
    );

    for dry_run in [true, false] {
        let outcome = sync_or_preview(dry_run, &repo, &trust_state_opts()).unwrap();

        assert_eq!(
            outcome.conflicts,
            vec!["a.bin".to_string()],
            "a locally modified file must surface as a conflict once trust-state is downgraded"
        );
        assert_eq!(
            std::fs::read(tmp.path().join("a.bin")).unwrap(),
            b"local edit",
            "the trust-state fast path must not silently keep/overwrite the file while unvalidated"
        );
        assert!(
            StateStore::open(repo.layout())
                .unwrap()
                .validation_required(),
            "a scoped/incomplete sync must not clear the validation-required flag"
        );
    }
}

#[test]
fn standalone_planning_does_not_create_the_materialized_ledger() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "file.bin", b"data");
    assert!(StateStore::open_if_exists(repo.layout()).unwrap().is_none());
    let planned = plan(
        &repo,
        &gat_core::selection::Selection::root(),
        ReconciliationPolicy::default(),
    )
    .unwrap();
    assert!(matches!(
        planned.actions.as_slice(),
        [SyncAction::Publish(Publication {
            kind: PublishKind::Materialize,
            ..
        })]
    ));
    assert!(StateStore::open_if_exists(repo.layout()).unwrap().is_none());
    assert!(!tmp.path().join("file.bin").exists());
}

/// A full, unrestricted `ReconciliationPolicy::Validate` sync re-establishes
/// trust in the materialized ledger and clears the validation-required
/// flag, so a later `ReconciliationPolicy::TrustState` sync may resume trusting
/// it.
#[test]
fn a_full_validated_sync_clears_the_validation_required_flag() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &SyncOptions::default()).unwrap();

    StateStore::open(repo.layout())
        .unwrap()
        .set_validation_required(true)
        .unwrap();

    sync(&repo, &SyncOptions::default()).unwrap();

    assert!(
        !StateStore::open(repo.layout())
            .unwrap()
            .validation_required(),
        "a full validated sync must clear the validation-required flag"
    );
}

/// A clean, unscoped `ReconciliationPolicy::TrustState` sync (the fast path) must
/// record a `.gitignore` fingerprint that matches the current desired
/// lock set/`git.ignore_patterns`, so the *next* clean sync can
/// skip reconciling the block -- and, crucially, skip loading the
/// full desired lock entirely.
#[test]
fn clean_sync_records_a_gitignore_fingerprint_matching_current_desired_state() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");

    sync(&repo, &trust_state_opts()).unwrap();

    let mut store = StateStore::open(repo.layout()).unwrap();
    let cfg = repo.load_config().unwrap();
    // The write just happened, and its post-write proof describes
    // exactly the bytes just written, so it is recorded immediately
    // -- either a stat-proof match or a content-confirmed match is
    // acceptable, but the fast path must never fall back to a full
    // rebuild.
    let status =
        crate::gitignore::reconcile_proven(&repo, &mut store.gitignore_state(), &cfg, &[]).unwrap();
    assert_eq!(
        status,
        Some(crate::gitignore::GitIgnoreStatus {
            changed: false,
            count: 1,
        }),
        "expected a fast-path match, not a rebuild"
    );
}

/// The trust-state counterpart of the validated `.gitignore` test above:
/// reading the whole file on every sync would be O(tracked paths).
#[test]
fn clean_sync_does_not_read_gitignore_once_its_stat_is_safely_unchanged() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &trust_state_opts()).unwrap();

    let reads_before = gat_io::gitignore_test_support::content_read_count();
    let outcome = sync(&repo, &trust_state_opts()).unwrap();

    assert_eq!(
        gat_io::gitignore_test_support::content_read_count(),
        reads_before,
        "a clean sync must not read `.gitignore`"
    );
    assert!(
        outcome
            .gitignore
            .is_some_and(|gitignore| !gitignore.changed)
    );
}

/// Changing `git.ignore_patterns` between syncs must still trigger
/// a full reconciliation on the next clean sync, even though
/// nothing in `gat.lock` itself changed -- the fingerprint has to
/// fold in every input of the block, not just the desired lock set.
#[test]
fn sync_reconciles_gitignore_after_ignore_patterns_change_alone() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    let mut cfg = repo.load_config().unwrap();
    track(&repo, "data/a.bin", b"hello");
    sync(&repo, &trust_state_opts()).unwrap();
    let before = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(before.contains("data/a.bin"));

    cfg.git.ignore_patterns = Some(vec![
        gat_core::git_ignore::GitIgnorePattern::parse("/data/").unwrap(),
    ]);
    repo.write_config_fixture(&cfg).unwrap();

    sync(&repo, &trust_state_opts()).unwrap();

    let after = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(after.contains("/data/"));
    assert!(
        !after.contains("data/a.bin"),
        "the exact rule should be suppressed once the pattern covers it"
    );
}

/// The fingerprint alone only proves the *inputs* to reconciling
/// `.gitignore` are unchanged; deleting the file
/// between two otherwise-clean syncs must still reconcile it again,
/// not be masked by an unchanged fingerprint.
#[test]
fn sync_rewrites_gitignore_after_it_was_deleted_between_clean_syncs() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &trust_state_opts()).unwrap();
    let gitignore_path = tmp.path().join(".gitignore");
    assert!(gitignore_path.exists());

    std::fs::remove_file(&gitignore_path).unwrap();

    sync(&repo, &trust_state_opts()).unwrap();

    let text = std::fs::read_to_string(&gitignore_path).unwrap();
    assert!(text.contains("a.bin"));
}

/// Externally editing/removing gat's managed block (while leaving the
/// file itself in place) must also be detected and repaired, not
/// masked by an unchanged desired-lock/`git.ignore_patterns`
/// fingerprint.
#[test]
fn sync_repairs_an_externally_modified_managed_block() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"hello");
    sync(&repo, &trust_state_opts()).unwrap();
    let gitignore_path = tmp.path().join(".gitignore");

    // Simulate external tampering: drop the whole file's content down
    // to something without Gat's managed block.
    std::fs::write(&gitignore_path, "# hand-edited, no gat block\n").unwrap();

    sync(&repo, &trust_state_opts()).unwrap();

    let text = std::fs::read_to_string(&gitignore_path).unwrap();
    assert!(text.contains("a.bin"));
    assert!(text.contains("# hand-edited, no gat block"));
}

#[test]
fn concurrent_sync_attempts_do_not_corrupt_state() {
    let tmp = git_repo();
    let repo = std::sync::Arc::new(repository(tmp.path()));
    for i in 0..20 {
        track(
            &repo,
            &format!("f{i}.bin"),
            format!("content-{i}").as_bytes(),
        );
    }

    let start = std::sync::Arc::new(std::sync::Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let repo = repo.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                sync(&repo, &SyncOptions::default())
            })
        })
        .collect();
    let mut succeeded = 0;
    for handle in handles {
        match handle.join().unwrap() {
            Ok(_) => succeeded += 1,
            // Contention may exceed the product's bounded lock wait. A
            // rejected attempt must still leave the successful sync intact.
            Err(error) => assert!(
                matches!(
                    error.kind(),
                    error::SyncErrorKind::MutationAuthority(
                        error::MutationAuthorityFailureKind::Access(
                            crate::RepositoryAccessFailureKind::RepositoryLocked
                        )
                    )
                ),
                "unexpected sync failure: {error:?}"
            ),
        }
    }
    assert!(
        succeeded > 0,
        "at least one contender must acquire the lock"
    );

    let state = load_materialized_for_test(&repo).unwrap();
    assert_eq!(state.entries.len(), 20);
    for i in 0..20 {
        assert_eq!(
            std::fs::read(tmp.path().join(format!("f{i}.bin"))).unwrap(),
            format!("content-{i}").as_bytes()
        );
    }
}

#[test]
fn is_clean_and_did_nothing_account_for_corrupted() {
    let mut outcome = SyncOutcome::default();
    assert!(outcome.is_clean());
    assert!(outcome.did_nothing());
    outcome.corrupted.push((
        GatPath::parse_canonical("a.bin").unwrap(),
        gat_core::oid::Oid::from_hex(&"0".repeat(64)).unwrap(),
    ));
    assert!(!outcome.is_clean());
    assert!(!outcome.did_nothing());
}

#[cfg(unix)]
#[test]
fn planner_failure_flushes_mutations_from_an_earlier_window() {
    let tmp = git_repo();
    let repo = repository(tmp.path());
    track(&repo, "a.bin", b"first");
    let second = track(&repo, "z.bin", b"second");
    let object = repo
        .resolved_cache_root()
        .unwrap()
        .object_path_for_test(&second.oid);
    let parent = object.parent().unwrap();
    std::fs::remove_file(&object).unwrap();
    std::fs::remove_dir(parent).unwrap();
    // A cache-path ELOOP is a verification/planner error, before the second
    // action ever reaches the execution sink.
    std::os::unix::fs::symlink(parent.file_name().unwrap(), parent).unwrap();
    let mut limits = crate::limits::ExecutionLimits::tiny();
    limits.sync.merge_window = std::num::NonZeroUsize::new(1).unwrap();
    let error = sync_in_session(
        &repo,
        &SyncOptions::default(),
        crate::session::Session::with_limits(limits),
    )
    .unwrap_err();
    assert!(matches!(error.kind(), SyncErrorKind::Cache(_)));
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"first");
    let materialized = crate::repository_mutation::load_materialized_for_test(&repo).unwrap();
    assert!(
        materialized
            .entries
            .iter()
            .any(|entry| entry.path == "a.bin"),
        "already successful mutations must be persisted on planner failure"
    );
    assert!(!tmp.path().join("z.bin").exists());
}

/// A fresh sync spanning several merge windows must materialize and
/// durably persist every path. Paths share one object to keep the
/// fixture small.
#[test]
fn fresh_sync_beyond_one_merge_batch_materializes_every_path() {
    for options in [SyncOptions::default(), trust_state_opts()] {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut limits = crate::limits::ExecutionLimits::tiny();
        let merge_window = 3;
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let count = merge_window * 2 + 1;
        let ingested = repo
            .resolved_cache_root()
            .unwrap()
            .writer()
            .ingest(&b"data"[..])
            .unwrap()
            .0;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.publish_lock_fixture(&lock).unwrap();

        let outcome = sync_with_limits(&repo, &options, limits).unwrap();
        assert_eq!(outcome.materialized, count);
        assert!(outcome.is_clean());

        for i in 0..count {
            assert_eq!(
                std::fs::read(tmp.path().join(format!("file-{i:06}.bin"))).unwrap(),
                b"data"
            );
        }

        // The materialized-state DB (written through `ExecutePlanSink`'s
        // own connection, separate from the one the merge streamed reads
        // from) must agree there is nothing left dirty -- confirms every
        // merge batch was actually persisted, not just written to disk.
        let store = StateStore::open(repo.layout()).unwrap();
        assert!(!store.has_dirty().unwrap());

        // A second sync must be a true no-op.
        let outcome = sync_with_limits(&repo, &options, limits).unwrap();
        assert!(outcome.did_nothing());
    }
}
