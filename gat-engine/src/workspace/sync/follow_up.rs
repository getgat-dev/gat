//! The follow-up pass after a transfer: once a fetch or repair may have
//! cached the objects a mutating pass lacked, only the paths that pass left
//! missing or corrupted are decided again, so its cost follows what stayed
//! unresolved rather than the selection.

use super::{Result, SyncOptions, SyncOutcome, execute, plan, set_phase};
use gat_core::lexical_path::GatPath;
use gat_core::progress::{ProgressActivity, ProgressHandle};
use gat_io::StateStore;

/// Re-decides every path `first` reported missing or corrupted, from the
/// current cache and working tree, and returns one outcome for both passes.
///
/// `first` must be the outcome of [`super::sync_from_snapshot`] with the
/// same selection, policy and force, through the same operation. A `first`
/// that was only planned applied nothing, so the whole pass runs. After an
/// applied `first`, only its unresolved paths are retried: no other path can
/// change its decision because a transfer cached an object: every other
/// path was applied or left as a conflict or an obstruction that no object
/// resolves, and removals the retried paths may wait for were applied by
/// `first`. Paths are planned by exact lookups under `opts`' policy and
/// force, so `--force` and trust-state mode decide them as `first` would.
/// The managed exclude block depends only on `gat.lock`, which `first`
/// already reconciled.
///
/// The merged outcome adds both passes' work, keeps `first`'s conflicts and
/// obstructions together with any the retried paths now meet, in path
/// order, and takes the missing and corrupted paths from the retry. As after
/// a full validated sync, a clean outcome of an unrestricted selection marks
/// a rebuilt materialized ledger trustworthy again.
///
/// # Errors
///
/// Fails like [`super::sync_from_snapshot`] when mutation authority, the
/// desired or materialized state, the cache, or the working tree cannot be
/// read or updated.
pub fn sync_unresolved(
    operation: &mut crate::operation::Operation<'_>,
    opts: &SyncOptions,
    mut first: SyncOutcome,
    progress: Option<&ProgressHandle>,
) -> Result<SyncOutcome> {
    if first.dry_run {
        return super::sync_from_snapshot(operation, opts, progress);
    }
    // The retried pass reports these paths afresh, so they move out.
    let paths: Vec<GatPath> = std::mem::take(&mut first.missing)
        .into_iter()
        .chain(std::mem::take(&mut first.corrupted))
        .map(|(path, _)| path)
        .collect();
    if paths.is_empty() {
        return Ok(first);
    }
    let mut guard = operation.mutate()?;
    let mut store = super::open_revalidated_store(&guard, progress)?;

    let (repo, snapshot, session) = guard.operation_mut().split_for_sync();
    let cache_root = snapshot.cache_root();
    let mode = snapshot.materialization_strategy();
    let merge_window = session.limits().sync.merge_window;
    let policy = opts.policy.for_ledger(store.validation_required());

    set_phase(progress, ProgressActivity::ReconcilingWorkingTree);
    // As in a full pass, the sink writes through a second connection while
    // `store` serves the desired rows.
    let mut write_store = StateStore::open(repo.layout())?;
    let retried = session
        .cache_session_mut()
        .sync_scoped_cache(cache_root, |cache| {
            execute::ExecutePlanSink::new(repo, cache, mode, &mut write_store, opts.force).run(
                |sink| {
                    plan::plan_paths_into_sink(
                        repo,
                        cache,
                        &store,
                        &paths,
                        policy,
                        merge_window,
                        sink,
                    )
                },
            )
        })?;
    let outcome = merged(first, retried);
    super::trust_proven_ledger(opts, &outcome, &mut store)?;
    Ok(outcome)
}

/// One outcome for a pass and the retry of its missing and corrupted paths.
fn merged(first: SyncOutcome, retried: SyncOutcome) -> SyncOutcome {
    let mut conflicts = first.conflicts;
    conflicts.extend(retried.conflicts);
    conflicts.sort_unstable();
    let mut obstructed = first.obstructed;
    obstructed.extend(retried.obstructed);
    obstructed.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    SyncOutcome {
        materialized: first.materialized + retried.materialized,
        replaced: first.replaced + retried.replaced,
        removed: first.removed + retried.removed,
        rematerialized: first.rematerialized + retried.rematerialized,
        conflicts,
        obstructed,
        missing: retried.missing,
        corrupted: retried.corrupted,
        dry_run: false,
        excludes_changed: first.excludes_changed,
        excludes_count: first.excludes_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::sync::test_fixtures::track;
    use crate::workspace::sync::{Obstruction, ReconciliationPolicy, sync_from_snapshot};
    use gat_core::oid::Oid;

    const UNCHANGED_FILES: usize = 40;

    fn operation(repo: &crate::Repository) -> crate::operation::Operation<'_> {
        super::super::test_operation(repo, crate::session::Session::for_test())
    }

    fn path(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    /// Evicts `oid` from the cache, as if it had never been fetched.
    fn evict(repo: &crate::Repository, oid: &Oid) {
        let root = repo.resolved_cache_root().unwrap();
        root.make_object_writable_for_test(oid).unwrap();
        std::fs::remove_file(root.object_path_for_test(oid)).unwrap();
    }

    /// Caches `content` through `operation`'s session, as a fetch does.
    fn fetch(operation: &mut crate::operation::Operation<'_>, content: &[u8]) {
        let (_, snapshot, session) = operation.split_for_sync();
        let cache_root = snapshot.cache_root();
        let (_, publication) = cache_root.writer().ingest(content).unwrap();
        session
            .cache_session_mut()
            .record_publications(cache_root, &mut vec![publication]);
    }

    fn probes() -> usize {
        gat_io::worktree_test_support::status_probes()
    }

    /// A checkout of many synced files plus `wanted.bin`, whose object is
    /// missing, a locally edited managed file (a conflict), and a desired
    /// path a directory of unmanaged data occupies (an obstruction).
    fn checkout(repo: &crate::Repository, root: &std::path::Path) -> Oid {
        for index in 0..UNCHANGED_FILES {
            track(
                repo,
                &format!("files/{index:03}.bin"),
                format!("{index}").as_bytes(),
            );
        }
        track(repo, "edited.bin", b"managed");
        crate::workspace::sync::sync(repo, &SyncOptions::default()).unwrap();
        std::fs::write(root.join("edited.bin"), b"edited").unwrap();
        track(repo, "blocked.bin", b"blocked");
        std::fs::create_dir(root.join("blocked.bin")).unwrap();
        std::fs::write(root.join("blocked.bin/unmanaged"), b"data").unwrap();
        let wanted = track(repo, "wanted.bin", b"wanted").oid;
        evict(repo, &wanted);
        wanted
    }

    /// Once the missing object is cached, the follow-up inspects only its
    /// path, writes it, and reports the first pass's conflict (found only
    /// when validating) and obstruction once each, under validation and
    /// trust alike.
    #[test]
    fn the_follow_up_inspects_only_the_paths_left_missing() {
        for policy in [
            ReconciliationPolicy::default(),
            ReconciliationPolicy::TrustState,
        ] {
            let tmp = crate::test_harness::git_repo();
            let repo = crate::test_harness::repository(tmp.path());
            let wanted = checkout(&repo, tmp.path());
            let opts = SyncOptions {
                policy,
                ..SyncOptions::default()
            };
            let mut operation = operation(&repo);

            let first = sync_from_snapshot(&mut operation, &opts, None).unwrap();
            let validating = policy == ReconciliationPolicy::default();
            assert_eq!(first.missing, vec![(path("wanted.bin"), wanted)]);
            let conflicts = if validating {
                vec![path("edited.bin")]
            } else {
                Vec::new()
            };
            assert_eq!(first.conflicts, conflicts, "{policy:?}");
            assert_eq!(
                first.obstructed,
                vec![(path("blocked.bin"), Obstruction::Directory)]
            );
            fetch(&mut operation, b"wanted");
            let before = probes();
            let outcome = sync_unresolved(&mut operation, &opts, first.clone(), None).unwrap();
            let inspected = probes() - before;

            assert_eq!(inspected, usize::from(validating), "{policy:?}");
            assert!(outcome.missing.is_empty() && outcome.corrupted.is_empty());
            assert_eq!(outcome.materialized, first.materialized + 1, "{policy:?}");
            assert_eq!(outcome.replaced, first.replaced);
            assert_eq!(outcome.removed, first.removed);
            assert_eq!(outcome.excludes_count, first.excludes_count);
            assert_eq!(outcome.conflicts, first.conflicts);
            assert_eq!(outcome.obstructed, first.obstructed);
            assert_eq!(
                std::fs::read(tmp.path().join("wanted.bin")).unwrap(),
                b"wanted"
            );
        }
    }

    /// A follow-up whose object is still missing reports exactly what the
    /// first pass reported, without counting its work twice.
    #[test]
    fn a_follow_up_without_the_object_repeats_the_first_report() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        checkout(&repo, tmp.path());
        let opts = SyncOptions::default();
        let mut operation = operation(&repo);

        let first = sync_from_snapshot(&mut operation, &opts, None).unwrap();
        let outcome = sync_unresolved(&mut operation, &opts, first.clone(), None).unwrap();

        assert_eq!(format!("{outcome:?}"), format!("{first:?}"));
        assert!(!tmp.path().join("wanted.bin").exists());
    }

    /// Under `--force`, a locally edited file whose object was missing is
    /// reported missing; once fetched, the follow-up replaces it as a full
    /// forced pass would.
    #[test]
    fn a_forced_follow_up_replaces_an_edited_file_once_its_object_arrives() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        track(&repo, "a.bin", b"original");
        crate::workspace::sync::sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::write(tmp.path().join("a.bin"), b"edited").unwrap();
        let oid = track(&repo, "a.bin", b"desired").oid;
        evict(&repo, &oid);
        let opts = SyncOptions {
            force: true,
            ..SyncOptions::default()
        };
        let mut operation = operation(&repo);

        let first = sync_from_snapshot(&mut operation, &opts, None).unwrap();
        assert_eq!(first.missing, vec![(path("a.bin"), oid)]);
        fetch(&mut operation, b"desired");
        let outcome = sync_unresolved(&mut operation, &opts, first, None).unwrap();

        assert!(outcome.is_clean(), "{outcome:?}");
        assert_eq!(outcome.replaced, 1);
        assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"desired");
    }

    /// A rebuilt ledger stays untrusted after a pass that left an object
    /// missing, and becomes trusted once the follow-up resolves it, as a
    /// clean full pass would make it.
    #[test]
    fn a_clean_follow_up_marks_a_rebuilt_ledger_trustworthy() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        track(&repo, "kept.bin", b"kept");
        let wanted = track(&repo, "wanted.bin", b"wanted").oid;
        evict(&repo, &wanted);
        StateStore::open(repo.layout())
            .unwrap()
            .set_validation_required(true)
            .unwrap();
        let opts = SyncOptions::default();
        let mut operation = operation(&repo);
        let validation_required = || {
            StateStore::open(repo.layout())
                .unwrap()
                .validation_required()
        };

        let first = sync_from_snapshot(&mut operation, &opts, None).unwrap();
        assert!(validation_required());
        fetch(&mut operation, b"wanted");
        let outcome = sync_unresolved(&mut operation, &opts, first, None).unwrap();

        assert!(outcome.is_clean(), "{outcome:?}");
        assert!(!validation_required());
    }
}
