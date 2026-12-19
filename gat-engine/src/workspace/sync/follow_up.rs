//! Reconcile just the paths that lacked usable content. A working copy
//! later in the same pass and a subsequent transfer both require a fresh
//! check of the destination before it can be changed.

use super::{FileCredits, Result, SyncOptions, SyncOutcome, SyncProgress, plan, set_phase};
use crate::operation::Operation;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_core::progress::{ProgressActivity, ProgressHandle};
use gat_io::{CacheClient, RecoveryMode, RecoverySources, StateStore};
use std::collections::HashMap;
use std::num::NonZeroUsize;

/// Keep the ordinary missing-path report as the only list of destinations.
/// A later recovery can make some of those paths actionable. Never carry
/// an earlier approval to overwrite a working file into the retry.
#[derive(Debug, Default)]
pub(super) struct LocalRecovery {
    // Index unresolved objects lazily. A wholly empty checkout receives no
    // local publications and never needs a second copy of the missing IDs.
    indexed: usize,
    pending: HashMap<Oid, bool>,
}

#[derive(Default)]
struct LocalRetries {
    destinations: Vec<GatPath>,
    changed_sources: Vec<GatPath>,
}

impl LocalRecovery {
    pub(super) fn record(&mut self, missing: &[(GatPath, Oid)], oid: Oid) {
        if missing.is_empty() {
            return;
        }
        // The ordered sink only appends during the pass. A publication
        // matters only if an earlier window already reported this ID.
        for (_, pending) in &missing[self.indexed..] {
            self.pending.entry(*pending).or_default();
        }
        self.indexed = missing.len();
        if let Some(resolved) = self.pending.get_mut(&oid) {
            *resolved = true;
        }
    }

    pub(super) fn recovered(&self, oid: &Oid) -> bool {
        self.pending.get(oid) == Some(&true)
    }

    pub(super) fn retry(
        self,
        operation: &mut Operation<'_>,
        store: &mut StateStore,
        opts: &SyncOptions,
        progress: Option<SyncProgress<'_>>,
        outcome: &mut SyncOutcome,
    ) -> Result<Option<FileCredits>> {
        if outcome.missing.is_empty() {
            return Ok(None);
        }
        let (repo, snapshot, session) = operation.split_for_sync();
        let retries = session
            .cache_session_mut()
            .sync_scoped_cache(snapshot.cache_root(), |cache| {
                self.resolved_paths(repo, cache, store, &opts.selection, outcome)
            })?;
        // The first pass counted the warm sources. With fetching enabled,
        // destinations still need credit at publication or transfer.
        let retry = progress.filter(|progress| progress.transfers.fetch);
        let missing = outcome.missing.len();
        for (paths, progress) in [
            (&retries.changed_sources, None),
            (&retries.destinations, retry),
        ] {
            if !paths.is_empty() {
                apply_paths(
                    operation,
                    store,
                    opts,
                    RetryPaths::Local(paths),
                    progress,
                    outcome,
                )?;
            }
        }
        if outcome.missing.len() == missing {
            return Ok(None);
        }
        // A forced checkout can now need a download for an already counted
        // source. Keep credits aligned with the final transfer selection.
        Ok(
            (!retries.changed_sources.is_empty() && retry.is_some_and(|p| p.files.is_enabled()))
                .then(|| {
                    outcome
                        .missing
                        .iter()
                        .map(|(path, _)| retries.changed_sources.binary_search(path).is_ok())
                        .collect()
                }),
        )
    }

    fn resolved_paths(
        mut self,
        repo: &crate::Repository,
        cache: &CacheClient,
        store: &mut StateStore,
        selection: &gat_core::selection::Selection,
        outcome: &mut SyncOutcome,
    ) -> Result<LocalRetries> {
        let mut retries = LocalRetries::default();
        // Unchanged files normally need no cache access. Only seek out
        // their bytes if another selected path needs the same object.
        let mut missing: Vec<_> = outcome
            .missing
            .iter()
            .map(|(_, oid)| oid)
            .filter(|oid| cache.may_have_working_copy(oid) && !self.recovered(oid))
            .collect();
        if !missing.is_empty() {
            let mut sources = RecoverySources::from_store(
                repo.recovery_source(),
                store,
                selection,
                // Both lists are sorted by the completed first pass. A
                // known edit cannot be the unchecked warm copy we seek.
                |path| outcome.conflicts.binary_search(path).is_err(),
            )
            .for_validation();
            missing.sort_unstable();
            missing.dedup();
            let result: Result<()> = missing.chunks(gat_io::VERIFY_WINDOW).try_for_each(|chunk| {
                let oids: Vec<_> = chunk.iter().map(|&&oid| oid).collect();
                let results =
                    cache.recover_files(&mut sources, &oids, RecoveryMode::Publish, |_, path| {
                        outcome
                            .missing
                            .binary_search_by(|(pending, _)| pending.cmp(path))
                            .is_err()
                    });
                // All publications in this window have already completed,
                // including successes after the first failed lookup.
                let mut failure = None;
                for (oid, result) in oids.into_iter().zip(results) {
                    match result {
                        Ok(true) => {
                            self.pending.insert(oid, true);
                            outcome.recovered += 1;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            failure.get_or_insert(error);
                        }
                    }
                }
                repo.check_cancelled()?;
                if let Some(error) = failure {
                    return Err(error.into());
                }
                Ok(())
            });
            retries
                .changed_sources
                .extend(sources.mismatched_sources().cloned());
            retries.changed_sources.sort_unstable();
            // Even when cancellation or a failed publication prevents replay,
            // a contradicted stat must not outlive the recovery attempt.
            store.invalidate_proofs(cache.prepare_checkout(sources).pending())?;
            result?;
        }
        if !self.pending.is_empty() {
            retries.destinations = outcome
                .missing
                .extract_if(.., |(_, oid)| self.recovered(oid))
                .map(|(path, _)| path)
                .collect();
        }
        Ok(retries)
    }
}

/// Re-decides every path `first` reported missing or corrupted, from the
/// current cache and working tree, and returns one outcome for both passes.
///
/// `first` must be the outcome of [`super::sync_from_snapshot`] with the
/// same selection, policy and force, through the same operation. If either
/// pass is a preview, this runs a fresh reconciliation under `opts`. A
/// preview reports only what would still change, excluding earlier work.
///
/// Two applying passes only need to retry paths that lacked usable cache
/// content. The first pass already applied the removals those paths may
/// depend on and reconciled `.gitignore`. Fetching cannot resolve an
/// obstruction or a conflicting local edit.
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
pub(super) fn sync_unresolved(
    operation: &mut Operation<'_>,
    opts: &SyncOptions,
    mut first: SyncOutcome,
    progress: Option<RetryProgress<'_>>,
) -> Result<SyncOutcome> {
    let files = progress.map(|progress| progress.files);
    if opts.dry_run || first.dry_run {
        return super::sync_from_snapshot(operation, opts, files);
    }
    if first.missing.is_empty() && first.corrupted.is_empty() {
        return Ok(first);
    }
    // The retry reads current identities from the store. Release the old
    // digests before it starts accumulating its own unresolved objects.
    let take_paths = |entries: &mut Vec<(GatPath, Oid)>| {
        std::mem::take(entries)
            .into_iter()
            .map(|(path, _)| path)
            .collect()
    };
    let paths = RetryPaths::Transferred {
        missing: take_paths(&mut first.missing),
        corrupted: take_paths(&mut first.corrupted),
        progress: progress.and_then(|retry| retry.fetch.map(|credits| (retry.files, credits))),
    };
    match retry(operation, opts, paths, files, &mut first) {
        Ok(()) => Ok(first),
        Err(error) => Err(error.after(first)),
    }
}

fn retry(
    operation: &mut Operation<'_>,
    opts: &SyncOptions,
    paths: RetryPaths<'_>,
    progress: Option<&ProgressHandle>,
    outcome: &mut SyncOutcome,
) -> Result<()> {
    let mut guard = operation.mutate()?;
    let mut store = super::open_revalidated_store(&guard, progress)?;

    set_phase(progress, ProgressActivity::ReconcilingWorkingTree);
    apply_paths(guard.operation_mut(), &store, opts, paths, None, outcome)?;
    super::finish_validation(opts, outcome, &mut store)
}

#[derive(Clone, Copy)]
pub(super) struct RetryProgress<'a> {
    pub files: &'a ProgressHandle,
    pub fetch: Option<&'a FileCredits>,
}

pub(super) enum RetryPaths<'a> {
    Local(&'a [GatPath]),
    Transferred {
        missing: Box<[GatPath]>,
        corrupted: Box<[GatPath]>,
        progress: Option<(&'a ProgressHandle, &'a FileCredits)>,
    },
}

impl RetryPaths<'_> {
    /// Transfer needs are two disjoint, ordered lists. Merge them directly
    /// into lookup windows. Only a stopped fetch can leave paths uncounted.
    pub(super) fn for_each_window(
        self,
        limit: NonZeroUsize,
        mut apply: impl FnMut(&[GatPath]) -> Result<()>,
    ) -> Result<()> {
        let limit = limit.get();
        let (missing, corrupted, progress) = match self {
            Self::Local(paths) => return paths.chunks(limit).try_for_each(apply),
            Self::Transferred {
                missing,
                corrupted,
                progress,
            } => (missing, corrupted, progress),
        };
        let total = missing.len() + corrupted.len();
        let mut missing = missing.into_iter().enumerate().peekable();
        let mut corrupted = corrupted.into_iter().peekable();
        let mut window = Vec::with_capacity(limit.min(total));
        let mut pending = 0;
        for processed in 1..=total {
            if let Some((index, path)) =
                missing.next_if(|(_, path)| corrupted.peek().is_none_or(|other| path < other))
            {
                if progress.is_some_and(|(_, credits)| !credits.contains(index)) {
                    pending += 1;
                }
                window.push(path);
            } else if let Some(path) = corrupted.next() {
                window.push(path);
            }
            if window.len() == limit || processed == total {
                apply(&window)?;
                if pending > 0
                    && let Some((files, _)) = progress
                {
                    files.inc(pending);
                }
                window.clear();
                pending = 0;
            }
        }
        Ok(())
    }
}

/// Both local recovery and remote transfers retry the current desired
/// and materialized rows, under the same validation policy as the first pass.
fn apply_paths(
    operation: &mut Operation<'_>,
    store: &StateStore,
    opts: &SyncOptions,
    paths: RetryPaths<'_>,
    progress: Option<SyncProgress<'_>>,
    outcome: &mut SyncOutcome,
) -> Result<()> {
    let repo = operation.repo();
    let merge_window = operation.limits().sync.merge_window;
    let checkout = plan::Checkout::new(store, &opts.selection);
    super::execute_plan(
        operation,
        &checkout,
        opts.force,
        outcome,
        progress,
        |cache, sink| {
            plan::plan_paths_into_sink(repo, cache, &checkout, paths, opts, merge_window, sink)
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::sync::test_fixtures::track;
    use crate::workspace::sync::{Obstruction, ReconciliationPolicy, sync_from_snapshot};
    use gat_core::oid::Oid;
    use gat_io::StateStore;

    const UNCHANGED_FILES: usize = 40;

    fn operation(repo: &crate::Repository) -> crate::operation::Operation<'_> {
        super::super::test_operation(repo, crate::session::Session::for_test())
    }

    fn path(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    #[test]
    fn a_stopped_fetch_credits_only_pending_paths_after_each_retry_window() {
        use gat_core::progress::{ActivityBackend, ProgressTask};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        #[derive(Default)]
        struct Count(AtomicU64);
        impl ActivityBackend for Count {
            fn inc(&self, delta: u64) {
                self.0.fetch_add(delta, Ordering::Relaxed);
            }
            fn set_activity(&self, _: &ProgressActivity) {}
            fn finish(&self) {}
        }

        let count = Arc::new(Count::default());
        let task = ProgressTask::from_backend(count.clone());
        let credits = [false, false, true, false, false].into_iter().collect();
        let paths = RetryPaths::Transferred {
            missing: ["a", "b", "c", "e", "g"].map(path).into(),
            corrupted: ["d", "f"].map(path).into(),
            progress: Some((&task.handle(), &credits)),
        };
        let mut positions = Vec::new();
        let mut seen = Vec::new();
        paths
            .for_each_window(NonZeroUsize::new(2).unwrap(), |window| {
                positions.push(count.0.load(Ordering::Relaxed));
                seen.extend_from_slice(window);
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, ["a", "b", "c", "d", "e", "f", "g"].map(path));
        assert_eq!(positions, [0, 2, 2, 3]);
        assert_eq!(count.0.load(Ordering::Relaxed), 4);
    }

    /// Evicts `oid` from the cache, as if it had never been fetched.
    fn evict(repo: &crate::Repository, oid: &Oid) {
        let root = repo.resolved_cache_root().unwrap();
        root.make_object_writable_for_test(oid).unwrap();
        std::fs::remove_file(root.object_path_for_test(oid)).unwrap();
    }

    /// Caches `content` through `operation`'s session, as a fetch does.
    fn fetch(operation: &mut Operation<'_>, content: &[u8]) {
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

    #[test]
    fn retry_index_retains_only_objects_needed_before_publication() {
        let first = Oid::from_bytes([1; 32]);
        let second = Oid::from_bytes([2; 32]);
        let mut missing = vec![(path("a"), first)];
        let mut local = LocalRecovery::default();
        for byte in 2..=255 {
            local.record(&missing, Oid::from_bytes([byte; 32]));
        }
        assert_eq!(local.pending.len(), 1);
        assert!(!local.recovered(&first));
        local.record(&missing, first);
        missing.extend([(path("b"), second), (path("c"), first)]);
        local.record(&missing, second);
        assert_eq!(local.pending.len(), 2);
        assert!(local.recovered(&first) && local.recovered(&second));
    }

    #[test]
    fn a_late_recovery_read_can_disprove_an_earlier_stat_match() {
        use crate::workspace::sync::sync;
        use crate::workspace::sync::test_fixtures::{edit_preserving_stat, set_strategy};

        for force in [false, true] {
            let tmp = crate::test_harness::git_repo();
            let repo = crate::test_harness::repository(tmp.path());
            set_strategy(&repo, "copy");
            let first = track(&repo, "a", b"shared");
            track(&repo, "b", b"shared");
            track(&repo, "c", b"shared");
            sync(&repo, &SyncOptions::default()).unwrap();

            // Evict only the object. Warm sync first accepts a and c on
            // stat evidence, then reads them in order to restore b.
            evict(&repo, &first.oid);
            let edited = tmp.path().join("a");
            edit_preserving_stat(&edited, b"edited");
            std::fs::remove_file(tmp.path().join("b")).unwrap();
            let options = SyncOptions {
                force,
                ..Default::default()
            };
            let preview = sync(
                &repo,
                &SyncOptions {
                    dry_run: true,
                    ..options.clone()
                },
            )
            .unwrap();
            assert_eq!(preview.conflicts.len(), usize::from(!force));
            assert_eq!(preview.replaced, usize::from(force));
            assert_eq!(preview.materialized, 1);
            assert_eq!(preview.recovered, 1);
            assert_eq!(std::fs::read(&edited).unwrap(), b"edited");
            let outcome = sync(&repo, &options).unwrap();
            assert_eq!(preview.conflicts, outcome.conflicts);
            assert_eq!(preview.replaced, outcome.replaced);
            assert_eq!(outcome.recovered, 1);
            assert_eq!(std::fs::read(tmp.path().join("b")).unwrap(), b"shared");
            if force {
                assert!(outcome.is_clean());
                assert_eq!(std::fs::read(edited).unwrap(), b"shared");
            } else {
                assert_eq!(outcome.conflicts, std::slice::from_ref(&first.path));
                let retry = SyncOptions {
                    policy: ReconciliationPolicy::Validate {
                        rematerialize: true,
                    },
                    ..Default::default()
                };
                assert_eq!(sync(&repo, &retry).unwrap().conflicts, [first.path]);
                assert_eq!(std::fs::read(edited).unwrap(), b"edited");
            }
        }
    }

    #[test]
    fn a_warm_file_does_not_trigger_lookups_for_unrelated_misses() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let warm = track(&repo, "existing", b"unrelated");
        crate::workspace::sync::sync(&repo, &SyncOptions::default()).unwrap();
        let mut store = StateStore::open(repo.layout()).unwrap();
        let cache = repo.resolved_cache_root().unwrap().open_client();
        let prior = store.materialized_rows_for([&warm.path]).unwrap();
        let batch = gat_io::WorktreeValidation::begin(&cache, None, RecoveryMode::Publish, false)
            .unwrap()
            .verify_files(
                &repo.recovery_source(),
                &[gat_io::WorktreeCheck::Desired {
                    entry: &warm,
                    prior: Some(&prior[0]),
                }],
                || {},
            );
        assert!(batch.files[0].is_ok());
        assert!(cache.may_have_working_copy(&warm.oid));
        let local = LocalRecovery::default();
        let absent: Vec<_> = (1_u8..=128)
            .map(|index| gat_core::lock::Entry {
                path: path(&format!("absent/{index:03}")),
                oid: Oid::from_bytes([index; 32]),
            })
            .collect();
        store
            .upsert_desired_for_test(&absent, gat_core::lock::LockShardLevels::FLAT)
            .unwrap();
        let mut outcome = SyncOutcome {
            missing: absent.into_iter().map(|e| (e.path, e.oid)).collect(),
            ..Default::default()
        };
        let before = gat_io::state_test_support::snapshot().3;
        let paths = local
            .resolved_paths(
                &repo,
                &cache,
                &mut store,
                &gat_core::selection::Selection::root(),
                &mut outcome,
            )
            .unwrap();
        assert!(paths.destinations.is_empty());
        assert!(paths.changed_sources.is_empty());
        assert_eq!(outcome.missing.len(), 128);
        assert_eq!(gat_io::state_test_support::snapshot().3, before);
    }

    #[test]
    fn scoped_rename_after_fetch_recognizes_the_prior_and_rechecks_edits() {
        use crate::workspace::sync::test_fixtures::{set_strategy, untrack};
        use gat_core::lexical_path::GatSubpath;
        use gat_core::selection::Selection;

        for edited in [false, true] {
            let tmp = crate::test_harness::git_repo();
            let repo = crate::test_harness::repository(tmp.path());
            set_strategy(&repo, "copy");
            track(&repo, "Model.bin", b"original");
            crate::workspace::sync::sync(&repo, &SyncOptions::default()).unwrap();
            untrack(&repo, "Model.bin");
            let wanted = track(&repo, "model.bin", b"replacement");
            evict(&repo, &wanted.oid);
            let file = tmp.path().join("model.bin");
            let opts = SyncOptions {
                selection: Selection::from_scope_patterns(
                    GatSubpath::Path(wanted.path.clone()),
                    Vec::new(),
                    Vec::new(),
                ),
                ..Default::default()
            };
            let mut operation = operation(&repo);
            let first = sync_from_snapshot(&mut operation, &opts, None).unwrap();
            assert_eq!(first.missing, [(wanted.path.clone(), wanted.oid)]);
            fetch(&mut operation, b"replacement");
            if edited {
                std::fs::write(&file, b"edited").unwrap();
            }
            let result = sync_unresolved(&mut operation, &opts, first, None).unwrap();
            if edited {
                assert_eq!(result.conflicts, [wanted.path]);
                assert_eq!(std::fs::read(file).unwrap(), b"edited");
            } else {
                assert!(result.is_clean(), "{result:?}");
                assert_eq!(std::fs::read(file).unwrap(), b"replacement");
            }
        }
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
            assert_eq!(outcome.gitignore, first.gitignore);
            assert_eq!(outcome.conflicts, first.conflicts);
            assert_eq!(outcome.obstructed, first.obstructed);
            assert_eq!(
                std::fs::read(tmp.path().join("wanted.bin")).unwrap(),
                b"wanted"
            );
        }
    }

    #[test]
    fn a_follow_up_preview_after_an_applying_pass_leaves_the_tree_untouched() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        track(&repo, "cached.bin", b"cached");
        let wanted = track(&repo, "wanted.bin", b"wanted").oid;
        evict(&repo, &wanted);
        let mut operation = operation(&repo);
        let mut opts = SyncOptions::default();
        let first = sync_from_snapshot(&mut operation, &opts, None).unwrap();
        assert_eq!(first.materialized, 1);
        assert_eq!(first.missing, [(path("wanted.bin"), wanted)]);

        fetch(&mut operation, b"wanted");
        opts.dry_run = true;
        let preview = sync_unresolved(&mut operation, &opts, first, None).unwrap();

        assert!(preview.dry_run);
        assert!(preview.is_clean());
        assert_eq!(preview.materialized, 1);
        assert!(!tmp.path().join("wanted.bin").exists());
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
