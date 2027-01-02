//! Applying classified [`super::SyncAction`]s: materializing, replacing and
//! removing worktree files through [`gat_io::WorktreeClient`]'s confinement
//! boundary, tallying [`super::SyncOutcome`] and updating materialized state.
//!
//! `preview` consumes the same resolved decisions without either capability.

use super::{
    Obstruction, PathDisposition, Publication, Result, SyncAction, SyncError, SyncOutcome,
    may_contain_later,
};
use crate::repository::Repository as Repo;
use gat_core::lexical_path::GatPath;
use gat_io::{
    CacheClient, RemovalReceipt, StateMutation, StateStore, WorktreeClient,
    WorktreeMaterialization as Materialization, WorktreeRetirement,
};

/// How many already-successful filesystem mutations accumulate before
/// their materialized-state changes are flushed in one durable
/// transaction (see [`PendingBatch`]). Chosen to keep at most a bounded
/// (not O(N)) amount of already-mutated-but-not-yet-durable filesystem
/// state exposed to a crash, while still turning a fresh/large sync's
/// state persistence from one commit per path into a small number of
/// commits overall.
const BATCH_SIZE: usize = 10000;

/// Filesystem mutations that have already succeeded, collected here
/// instead of being persisted one at a time, so their corresponding
/// materialized-state changes can be committed together in one
/// transaction via [`StateStore::apply_batch`]. `synchronous =
/// FULL` durability is unchanged -- every commit still fsyncs -- this
/// only reduces *how many* commits a sync needs, not how durable each
/// one is.
///
/// Invariant upheld by every caller: an entry is only ever pushed here
/// *after* its filesystem mutation has already succeeded, and the batch
/// is flushed before returning any error, so state can never claim a
/// filesystem mutation succeeded before it actually did. A crash can
/// leave at most one bounded batch of filesystem mutations ahead of
/// `SQLite`; those paths are still `dirty` and are safely reconciled again
/// on the next sync.
///
/// Mutations are stored in an ordered [`StateMutation`] list rather than
/// separate upsert/remove vectors, so [`Self::flush`] can preserve the
/// exact order actions were applied in (see [`StateMutation`]).
///
/// Opaque removal receipts piggyback on the same bounded batch/flush cadence.
/// A receipt exists only when this sync actually unlinked a file; after the
/// corresponding state mutations commit, the I/O capability consumes those
/// receipts to prune touched empty ancestors. A `NotFound` result still
/// reconciles materialized state but contributes no receipt. A plain `Vec`
/// remains sufficient because a plan never removes one path twice and the
/// private pruner deduplicates shared ancestors.
#[derive(Default)]
struct PendingBatch {
    ops: Vec<StateMutation>,
    removals: Vec<RemovalReceipt>,
    /// State-only removals have no effect until the ledger commits.
    forgotten: usize,
}

impl PendingBatch {
    const fn len(&self) -> usize {
        self.ops.len()
    }

    const fn is_full(&self) -> bool {
        self.len() >= BATCH_SIZE
    }

    /// Whether a flush would prune after an unlinked file.
    const fn has_removals(&self) -> bool {
        !self.removals.is_empty()
    }

    /// Records the logical state removal and, when a file was unlinked, the
    /// opaque receipt needed for later ancestor pruning.
    fn push_removal(
        &mut self,
        change: StateMutation,
        receipt: Option<RemovalReceipt>,
        outcome: &mut SyncOutcome,
    ) {
        if let Some(receipt) = receipt {
            outcome.removed += 1;
            self.removals.push(receipt);
        } else {
            self.forgotten += 1;
        }
        self.ops.push(change);
    }

    /// Persist and clear everything accumulated so far, in one
    /// transaction, then prune any directories left empty by this
    /// batch's removes. A no-op (no transaction opened, no pruning) when
    /// empty. Pruning runs *after* the state commit, so a directory it
    /// cannot remove never makes materialized state claim a removed file is
    /// still present.
    fn flush(
        &mut self,
        store: &mut StateStore,
        spellings: &gat_io::CheckoutSpellings<'_>,
        worktree: WorktreeClient<'_>,
        checkout: &mut gat_io::WorktreeCheckout<'_>,
        outcome: &mut SyncOutcome,
    ) -> Result<()> {
        if self.ops.is_empty() {
            return Ok(());
        }
        // A scoped checkout, an early error or a batch boundary can leave
        // the former spelling outside this transaction. Retire only actual
        // aliases, atomically with the new name, before any pruning.
        let aliases = spellings.retire_aliases(&mut self.ops, |path, old| {
            checkout.adopt_alias(path, old).map_err(SyncError::from)
        })?;
        store.apply_batch(&self.ops)?;
        outcome.removed += aliases;
        outcome.removed += std::mem::take(&mut self.forgotten);
        self.ops.clear();
        if !self.removals.is_empty() {
            let removed = std::mem::take(&mut self.removals);
            worktree.prune(&removed);
        }
        Ok(())
    }
}

/// Combines an action failure (`primary`, always returned to the caller as
/// the main error) with whatever a subsequent best-effort
/// [`PendingBatch::flush`] attempt produced. A flush failure here can only
/// ever mean an already-applied state mutation didn't get durably
/// committed -- strictly
/// secondary to the action failure that triggered the flush in the first
/// place, so it must never *replace* `primary`; it's folded in as extra
/// context instead, preserving the primary-error-plus-secondary-failure
/// wording used by command rollback reporting.
fn flush_after_failure(primary: SyncError, flush_result: Result<()>) -> SyncError {
    match flush_result {
        Ok(()) => primary,
        Err(flush_err) => SyncError::flush_after_failure(primary, flush_err),
    }
}

/// Execution boundary for streamed decisions. Successful mutations and stat refreshes share one ordered, bounded persistence batch.
/// Drive the producer through [`Self::run`] so every exit flushes pending state.
pub(super) struct ExecutePlanSink<'a> {
    repo: &'a Repo,
    worktree: WorktreeClient<'a>,
    cache: &'a CacheClient,
    mode: &'a gat_core::config::MaterializationStrategy,
    spellings: &'a gat_io::CheckoutSpellings<'a>,
    writer: Option<StateStore>,
    checkout: gat_io::WorktreeCheckout<'a>,
    pending: PendingBatch,
    flush_failed: bool,
    /// Publications a directory obstructed whose subtree has not yet streamed
    /// past. Path order streams a file before the removals of what its
    /// directory contains, so each is retried once a later path proves those
    /// removals were all applied (see [`Self::release_held`]). Each remains a
    /// prefix of the latest path, so these are bounded by its length.
    held: Vec<Publication>,
    /// The caller's, so the work applied before a failure stays recorded.
    outcome: &'a mut SyncOutcome,
}

impl<'a> ExecutePlanSink<'a> {
    pub(super) fn new(
        repo: &'a Repo,
        cache: &'a CacheClient,
        mode: &'a gat_core::config::MaterializationStrategy,
        spellings: &'a gat_io::CheckoutSpellings<'a>,
        outcome: &'a mut SyncOutcome,
    ) -> Self {
        Self {
            repo,
            worktree: repo.worktree_client(),
            cache,
            mode,
            spellings,
            writer: None,
            checkout: repo.worktree_client().checkout().with_spellings(spellings),
            pending: PendingBatch::default(),
            flush_failed: false,
            held: Vec::new(),
            outcome,
        }
    }

    /// Own the producer's completion boundary, including planner failures that
    /// occur between actions. An already-failed full-batch flush is never retried.
    pub(super) fn run<T>(mut self, produce: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let result = produce(&mut self);
        self.finish(result)
    }

    fn finish<T>(mut self, result: Result<T>) -> Result<T> {
        let result = result.and_then(|value| self.release_held(None).map(|()| value));
        self.outcome.sort_unresolved();
        match result {
            Ok(value) => {
                self.flush_pending()?;
                if let Some(writer) = &self.writer {
                    self.checkout.finish_aliases::<SyncError>(writer)?;
                }
                Ok(value)
            }
            Err(primary) if self.flush_failed => Err(primary),
            Err(primary) => Err(flush_after_failure(primary, self.flush_pending())),
        }
    }
}

impl ExecutePlanSink<'_> {
    /// The planner keeps its read snapshot open across batches. Only
    /// publications and metadata updates need a second connection. Open
    /// it before allowing any working file to change.
    fn prepare_writer(&mut self) -> Result<()> {
        if self.writer.is_none() {
            self.writer = Some(StateStore::open(self.repo.layout())?);
            self.repo.check_cancelled()?;
        }
        Ok(())
    }

    fn apply_action(&mut self, action: SyncAction) -> Result<PathDisposition> {
        match action {
            SyncAction::Publish(publication) => match self.publish(&publication)? {
                None => {}
                // Removals streaming later may still empty the directory.
                Some(Obstruction::Directory) => self.held.push(publication),
                // An ancestor's removal streams before its descendants, so a
                // non-directory still in the way is not gat's to remove.
                Some(obstruction @ Obstruction::Ancestor) => {
                    self.outcome
                        .record_obstruction(publication.path(), obstruction);
                }
            },
            SyncAction::Remove { path, guard } => match self.checkout.retire(&path, guard)? {
                WorktreeRetirement::Retired(receipt) => {
                    self.pending.push_removal(
                        StateMutation::remove_exact(path),
                        receipt,
                        self.outcome,
                    );
                }
                WorktreeRetirement::Renamed(change) => {
                    self.pending.push_removal(change, None, self.outcome);
                }
                WorktreeRetirement::Delegated => {}
                WorktreeRetirement::Changed => self.outcome.conflicts.push(path),
            },
            SyncAction::Forget(path) => {
                self.pending
                    .push_removal(StateMutation::remove_exact(path), None, self.outcome);
            }
            SyncAction::Unresolved(unresolved) => {
                return Ok(self.outcome.record_unresolved(unresolved));
            }
        }
        Ok(PathDisposition::Complete)
    }

    /// Publish `publication`, recording it once published. Returns what left
    /// its destination in place instead.
    fn publish(&mut self, publication: &Publication) -> Result<Option<Obstruction>> {
        #[cfg(any(test, feature = "test-support"))]
        if publication.kind == super::PublishKind::Rematerialize {
            test_support::record_do_rematerialize_call();
        }
        let published = self.checkout.materialize(
            self.cache,
            &publication.entry,
            self.mode,
            publication.guard,
        )?;
        Ok(match published {
            Materialization::Published(mutation) => {
                self.outcome.record_publication(publication.kind);
                self.pending.ops.push(mutation);
                None
            }
            Materialization::Obstructed(obstruction) => Some(obstruction),
            Materialization::Changed => {
                self.outcome.conflicts.push(publication.path().clone());
                None
            }
        })
    }

    /// Retry held publications whose subtree the stream has left: no path at
    /// or after `next`, or none at all once the producer finished, can lie
    /// beneath them, so every removal that could clear their directory has
    /// been applied. Pending removals are committed, and the directories they
    /// emptied pruned, before the retry. A directory that remains holds data
    /// gat does not manage, so its path is reported as obstructed even under
    /// `--force`.
    fn release_held(&mut self, next: Option<&GatPath>) -> Result<()> {
        let open =
            |held: &Publication| next.is_some_and(|next| may_contain_later(held.path(), next));
        if self.held.iter().all(open) {
            return Ok(());
        }
        let (still_open, released): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.held).into_iter().partition(open);
        self.held = still_open;
        // Only an unlinked file's pruning can clear a directory; without one
        // pending, committing early would change nothing on disk.
        if self.pending.has_removals() {
            self.flush_pending()?;
        }
        for publication in released {
            self.repo.check_cancelled()?;
            if let Some(obstruction) = self.publish(&publication)? {
                self.outcome
                    .record_obstruction(publication.path(), obstruction);
            }
            self.flush_if_full()?;
        }
        Ok(())
    }

    fn flush_pending(&mut self) -> Result<()> {
        let Some(writer) = &mut self.writer else {
            debug_assert!(self.pending.ops.is_empty());
            return Ok(());
        };
        let result = self.pending.flush(
            writer,
            self.spellings,
            self.worktree,
            &mut self.checkout,
            self.outcome,
        );
        self.flush_failed = result.is_err();
        result
    }

    fn flush_if_full(&mut self) -> Result<()> {
        if self.pending.is_full() {
            return self.flush_pending();
        }
        Ok(())
    }
}

impl super::PlanSink for ExecutePlanSink<'_> {
    fn recovery_mode(&self) -> gat_io::RecoveryMode {
        gat_io::RecoveryMode::Publish
    }

    fn recovered(&mut self, count: usize) {
        self.outcome.recovered += count;
    }

    fn advance(&mut self, next: &GatPath) -> Result<()> {
        self.release_held(Some(next))
    }

    fn apply(&mut self, action: SyncAction) -> Result<PathDisposition> {
        // One window can copy thousands of files.
        self.repo.check_cancelled()?;
        if !matches!(action, SyncAction::Unresolved(_)) {
            self.prepare_writer()?;
        }
        let disposition = self.apply_action(action)?;
        self.flush_if_full()?;
        Ok(disposition)
    }

    fn unchanged(&mut self, refresh: Option<StateMutation>) -> Result<()> {
        let Some(refresh) = refresh else {
            return Ok(());
        };
        self.prepare_writer()?;
        self.pending.ops.push(refresh);
        self.flush_if_full()
    }
}

/// Applies every action `produce` plans, in order, to the working tree and
/// the materialized state, adding what it did to `outcome` and counting each
/// finished path on `progress`. The sink writes through its own connection
/// because the caller's store stays borrowed by the planner's streaming
/// reads; WAL lets one writer and readers share the database.
pub(super) fn execute_plan<T>(
    operation: &mut crate::Operation<'_>,
    checkout: &super::plan::Checkout<'_>,
    force: bool,
    outcome: &mut SyncOutcome,
    progress: Option<super::progress::SyncProgress<'_>>,
    produce: impl FnOnce(&gat_io::CacheClient, &mut super::PlanTarget<'_>) -> Result<T>,
) -> Result<T> {
    let (repo, config, session) = operation.split_for_sync();
    repo.check_cancelled()?;
    let mode = config.config().cache.materialization_strategy();
    let completed = session
        .cache
        .sync_scoped_cache(config.cache_root(), |cache| {
            ExecutePlanSink::new(repo, cache, &mode, &checkout.spellings, outcome).run(|sink| {
                produce(
                    cache,
                    &mut super::PlanTarget {
                        force,
                        sink,
                        progress,
                    },
                )
            })
        })?;
    // The last file can trigger cancellation. Finish its receipts before
    // deciding whether to start a retry or reconcile the managed rules.
    repo.check_cancelled()?;
    Ok(completed)
}

/// Feed collected actions through the same execution boundary as streaming
/// plans. `.gitignore` is reconciled separately by the caller.
#[cfg(test)]
fn apply_actions(
    repo: &Repo,
    cache: &CacheClient,
    mode: &gat_core::config::MaterializationStrategy,
    actions: Vec<SyncAction>,
) -> Result<SyncOutcome> {
    use super::PlanSink as _;

    let mut outcome = SyncOutcome::default();
    ExecutePlanSink::new(
        repo,
        cache,
        mode,
        &gat_io::CheckoutSpellings::new(&StateStore::open(repo.layout())?, None),
        &mut outcome,
    )
    .run(|sink| {
        for action in actions {
            sink.action(action)?;
        }
        Ok(())
    })?;
    Ok(outcome)
}

/// Counts rematerializations across the passes of one sync, where
/// [`SyncOutcome::rematerialized`] reflects a single pass. A
/// `--repair --rematerialize` run must perform `N`, not `2N`, although
/// [`super::SyncPass`] plans the selection again after its transfers.
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_support {
    use std::cell::Cell;

    thread_local! {
        static DO_REMATERIALIZE_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn record_do_rematerialize_call() {
        DO_REMATERIALIZE_CALLS.with(|c| c.set(c.get() + 1));
    }

    pub fn do_rematerialize_calls() -> usize {
        DO_REMATERIALIZE_CALLS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_mutation::record_materialized_for_test as record_materialized;
    use crate::test_harness::git_repo;
    use crate::test_harness::repository;
    use crate::workspace::sync::Unresolved;
    #[cfg(unix)]
    use crate::workspace::sync::WorktreePathFailureKind;
    use crate::workspace::sync::preview::DryRunPlanSink;
    use crate::workspace::sync::test_fixtures::{
        ingest, materialized_paths, materialized_row, set_strategy, sync, track, untrack,
    };
    use crate::workspace::sync::{PlanSink, ReconciliationPolicy, SyncErrorKind, SyncOptions};
    use gat_core::lock::Entry;

    use gat_io::StateStore;

    #[test]
    fn preview_and_execution_account_for_every_resolved_action() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "replace.bin", b"old");
        let rematerialize = track(&repo, "rematerialize.bin", b"unchanged");
        let remove = track(&repo, "remove.bin", b"remove");
        track(&repo, "conflict.bin", b"local");
        sync(&repo, &SyncOptions::default()).unwrap();
        let create = track(&repo, "create.bin", b"created");
        let replace = track(&repo, "replace.bin", b"new");
        let conflict = track(&repo, "conflict.bin", b"desired");
        let actions = vec![
            SyncAction::materialize(create),
            SyncAction::replace(replace),
            SyncAction::rematerialize(rematerialize),
            SyncAction::remove(remove.path.clone()),
            SyncAction::Unresolved(Unresolved::MissingObject {
                path: GatPath::parse_canonical("missing.bin").unwrap(),
                oid: remove.oid,
            }),
            SyncAction::Unresolved(Unresolved::Corrupted {
                path: GatPath::parse_canonical("corrupted.bin").unwrap(),
                oid: remove.oid,
            }),
            SyncAction::Unresolved(Unresolved::Conflict(conflict.path)),
        ];
        let mut preview = DryRunPlanSink::new(&repo);
        for action in &actions {
            preview.action(action.clone()).unwrap();
        }
        preview
            .unchanged(Some(StateMutation::remove_exact(remove.path)))
            .unwrap();
        let preview = preview.finish().unwrap();
        assert!(preview.dry_run);
        assert!(!tmp.path().join("create.bin").exists());
        assert_eq!(
            std::fs::read(tmp.path().join("replace.bin")).unwrap(),
            b"old"
        );
        assert!(tmp.path().join("remove.bin").exists());
        assert!(materialized_row(&repo, "remove.bin").is_some());

        let executed = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &gat_core::config::MaterializationMode::Copy.into(),
            actions,
        )
        .unwrap();
        assert!(!executed.dry_run);
        assert_eq!(preview.materialized, executed.materialized);
        assert_eq!(preview.replaced, executed.replaced);
        assert_eq!(preview.rematerialized, executed.rematerialized);
        assert_eq!(preview.removed, executed.removed);
        assert_eq!(preview.conflicts, executed.conflicts);
        assert_eq!(preview.missing, executed.missing);
        assert_eq!(preview.corrupted, executed.corrupted);
        assert_eq!(executed.materialized, 1);
        assert_eq!(executed.replaced, 1);
        assert_eq!(executed.rematerialized, 1);
        assert_eq!(executed.removed, 1);
        assert_eq!(
            executed.conflicts,
            [GatPath::parse_canonical("conflict.bin").unwrap()]
        );
        assert_eq!(executed.missing.len(), 1);
        assert_eq!(executed.corrupted.len(), 1);
        assert_eq!(
            std::fs::read(tmp.path().join("conflict.bin")).unwrap(),
            b"local"
        );
        assert!(materialized_row(&repo, "remove.bin").is_none());
    }

    #[test]
    fn actions_and_state_refreshes_share_the_batch_limit_and_finish_flushes_the_tail() {
        for last_is_action in [false, true] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            let first = track(&repo, "first.bin", b"first");
            let tail = track(&repo, "tail.bin", b"tail");
            let cache = repo.resolved_cache_root().unwrap().open_client();
            let mode = gat_core::config::MaterializationMode::Copy.into();
            let mut outcome = SyncOutcome::default();
            let reader = StateStore::open(repo.layout()).unwrap();
            let spellings = gat_io::CheckoutSpellings::new(&reader, None);
            let mut sink = ExecutePlanSink::new(&repo, &cache, &mode, &spellings, &mut outcome);
            // No-op state removals fill the batch without extra filesystem work.
            let refresh =
                StateMutation::remove_exact(GatPath::parse_canonical("absent.bin").unwrap());
            for _ in 0..BATCH_SIZE - 2 {
                sink.unchanged(Some(refresh.clone())).unwrap();
            }
            assert_eq!(sink.pending.len(), BATCH_SIZE - 2);
            if last_is_action {
                sink.unchanged(Some(refresh)).unwrap();
                sink.action(SyncAction::materialize(first)).unwrap();
            } else {
                sink.action(SyncAction::materialize(first)).unwrap();
                assert!(materialized_row(&repo, "first.bin").is_none());
                sink.unchanged(Some(refresh)).unwrap();
            }
            assert_eq!(sink.pending.len(), 0);
            assert!(materialized_row(&repo, "first.bin").is_some());
            sink.action(SyncAction::materialize(tail)).unwrap();
            assert_eq!(sink.pending.len(), 1);
            assert!(materialized_row(&repo, "tail.bin").is_none());
            sink.finish(Ok(())).unwrap();
            assert_eq!(outcome.materialized, 2);
            assert!(materialized_row(&repo, "tail.bin").is_some());
        }
    }

    /// `--force` overwrites the edits it was shown. One made after a clean
    /// check is still a conflict, for both a removal and a publication.
    #[test]
    fn edits_after_a_clean_check_survive_even_a_forced_sync() {
        for (publish, force) in [(false, false), (false, true), (true, false), (true, true)] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            let entry = track(&repo, "file", b"managed");
            sync(&repo, &SyncOptions::default()).unwrap();
            if publish {
                track(&repo, "file", b"next");
                track(&repo, "new", b"new");
            } else {
                untrack(&repo, "file");
            }
            let planned = super::super::plan::plan_with_force(
                &repo,
                &gat_core::selection::Selection::root(),
                ReconciliationPolicy::default(),
                force,
            )
            .unwrap();
            std::fs::write(tmp.path().join("file"), b"concurrent edit").unwrap();
            std::fs::write(tmp.path().join("new"), b"concurrent file").unwrap();

            let result = apply_actions(
                &repo,
                &repo.resolved_cache_root().unwrap().open_client(),
                &Default::default(),
                planned.actions,
            )
            .unwrap();
            let context = format!("publish={publish} force={force}");
            let conflicts: &[&str] = if publish { &["file", "new"] } else { &["file"] };
            assert_eq!(result.conflicts, conflicts, "{context}");
            assert_eq!(
                std::fs::read(tmp.path().join("file")).unwrap(),
                b"concurrent edit"
            );
            assert_eq!(
                std::fs::read(tmp.path().join("new")).unwrap(),
                b"concurrent file"
            );
            assert_eq!(materialized_paths(&repo), [entry.path.as_str()]);
        }
    }

    #[test]
    fn a_clean_pass_needs_no_writer_and_open_failure_precedes_removal() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let cache = repo.resolved_cache_root().unwrap().open_client();
        // Keep a valid read snapshot separate from the obstructed writer.
        // Windows does not allow moving an open database out of the way.
        let other = tempfile::tempdir().unwrap();
        let reader =
            StateStore::open(&gat_io::RepositoryLayout::at(other.path().to_owned())).unwrap();
        let spellings = gat_io::CheckoutSpellings::new(&reader, None);
        std::fs::create_dir_all(tmp.path().join(".gat/state/state.sqlite3")).unwrap();
        let file = tmp.path().join("a.bin");
        std::fs::write(&file, b"present").unwrap();
        let path = GatPath::parse_canonical("a.bin").unwrap();
        let mut outcome = SyncOutcome::default();
        let mode = Default::default();
        ExecutePlanSink::new(&repo, &cache, &mode, &spellings, &mut outcome)
            .run(|sink| sink.unchanged(None))
            .unwrap();
        assert!(outcome.is_clean());
        let error = ExecutePlanSink::new(&repo, &cache, &mode, &spellings, &mut outcome)
            .run(|sink| sink.action(SyncAction::remove(path)).map(drop))
            .unwrap_err();
        assert!(matches!(error.kind(), SyncErrorKind::State(_)));
        assert_eq!(outcome.removed, 0);
        assert_eq!(std::fs::read(file).unwrap(), b"present");
    }

    #[test]
    fn a_failed_flush_counts_only_removals_that_changed_the_worktree() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let present = track(&repo, "a.bin", b"present");
        let missing = track(&repo, "b.bin", b"missing");
        sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::remove_file(tmp.path().join("b.bin")).unwrap();

        // A read-only connection makes the batch fail after the unlink.
        let store = StateStore::open_if_exists(repo.layout()).unwrap().unwrap();
        let cache = repo.resolved_cache_root().unwrap().open_client();
        let mut outcome = SyncOutcome::default();
        let error = ExecutePlanSink::new(
            &repo,
            &cache,
            &Default::default(),
            &gat_io::CheckoutSpellings::new(&StateStore::open(repo.layout()).unwrap(), None),
            &mut outcome,
        )
        .run(|sink| {
            sink.writer = Some(store);
            sink.action(SyncAction::remove(present.path))?;
            sink.action(SyncAction::Forget(missing.path))?;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(error.kind(), SyncErrorKind::State(_)));
        assert!(!tmp.path().join("a.bin").exists());
        assert_eq!(materialized_paths(&repo), ["a.bin", "b.bin"]);
        assert_eq!(outcome.removed, 1);
    }

    #[test]
    fn producer_cancellation_flushes_successful_actions_before_returning() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let entry = track(&repo, "first.bin", b"first");
        let cache = repo.resolved_cache_root().unwrap().open_client();
        let mut outcome = SyncOutcome::default();
        let error = ExecutePlanSink::new(
            &repo,
            &cache,
            &gat_core::config::MaterializationMode::Copy.into(),
            &gat_io::CheckoutSpellings::new(&StateStore::open(repo.layout()).unwrap(), None),
            &mut outcome,
        )
        .run(|sink| -> Result<()> {
            sink.action(SyncAction::materialize(entry))?;
            Err(crate::RepositoryError::Cancelled.into())
        })
        .unwrap_err();
        assert_eq!(outcome.materialized, 1);
        assert_eq!(
            error.kind(),
            &SyncErrorKind::MutationAuthority(
                super::super::MutationAuthorityFailureKind::Cancelled
            )
        );
        let materialized = crate::repository_mutation::load_materialized_for_test(&repo).unwrap();
        assert!(
            materialized
                .entries
                .iter()
                .any(|entry| entry.path == "first.bin")
        );
        assert_eq!(
            std::fs::read(tmp.path().join("first.bin")).unwrap(),
            b"first"
        );
    }

    /// `apply_actions` batches materialized-state persistence rather than
    /// committing after every single action (see `PendingBatch`), but a
    /// mid-plan failure must still flush whatever already succeeded
    /// before returning the error -- otherwise a retry after the failure
    /// would not see an accurate enough materialized-state view for the
    /// paths that were, in fact, already written to disk.
    #[test]
    #[cfg(unix)]
    fn a_failed_action_still_flushes_already_successful_mutations_in_its_pending_batch() {
        use std::os::unix::fs::symlink;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        let ok_entry = track(&repo, "ok.bin", b"hello");

        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), tmp.path().join("link")).unwrap();
        let bad_entry = Entry {
            path: gat_core::lexical_path::GatPath::parse_canonical("link/out.bin").unwrap(),
            oid: ok_entry.oid,
        };

        let plan = vec![
            SyncAction::materialize(ok_entry),
            SyncAction::materialize(bad_entry),
        ];
        let err = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            plan,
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

        let materialized = crate::repository_mutation::load_materialized_for_test(&repo).unwrap();
        assert!(
            materialized.entries.iter().any(|e| e.path == "ok.bin"),
            "the successful action's state must be flushed even though the plan failed overall"
        );
    }

    /// The post-error flush still commits an applied removal, and a
    /// directory it cannot prune adds nothing to the original error.
    #[cfg(unix)]
    #[test]
    fn a_directory_the_error_path_flush_cannot_prune_leaves_the_original_error_alone() {
        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        let leaf_entry = track(&repo, "a/leaf.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();

        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), tmp.path().join("link")).unwrap();
        let bad_entry = Entry {
            path: gat_core::lexical_path::GatPath::parse_canonical("link/out.bin").unwrap(),
            oid: leaf_entry.oid,
        };

        // Deny write on the repo root so `remove_dir("a")` -- attempted by
        // the post-error flush's pruning pass once "a/leaf.bin" is gone --
        // fails with a permission error although "a" is empty.
        let mut perms = std::fs::metadata(tmp.path()).unwrap().permissions();
        perms.set_mode(0o500);
        std::fs::set_permissions(tmp.path(), perms).unwrap();

        let plan = vec![
            SyncAction::remove(
                gat_core::lexical_path::GatPath::parse_canonical("a/leaf.bin").unwrap(),
            ),
            SyncAction::materialize(bad_entry),
        ];
        let err = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            plan,
        )
        .unwrap_err();

        let mut perms = std::fs::metadata(tmp.path()).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(tmp.path(), perms).unwrap();

        assert_eq!(
            err.kind(),
            &SyncErrorKind::WorktreePath {
                kind: WorktreePathFailureKind::SymlinkAncestor,
                path: "link/out.bin".to_string(),
            }
        );
        let source = std::error::Error::source(&err).unwrap();
        assert!(source.is::<gat_io::WorktreeMutationError>());
        assert!(tmp.path().join("a").is_dir());
        let materialized = crate::test_support::load_materialized_for_test(&repo).unwrap();
        assert!(materialized.entries.iter().all(|e| e.path != "a/leaf.bin"));
    }

    /// Regression test for the executor batching correctness bug: `a`
    /// (an old materialized file) transitioning to `a/b` (a new desired
    /// path nested beneath `a`'s location) executes as `Remove("a")` then
    /// `Materialize("a/b")` on the filesystem. Both mutations succeed and
    /// land in the *same* pending batch/transaction (well under
    /// `BATCH_SIZE`), so [`StateStore::apply_batch`] must persist
    /// them in that same order -- upserting `a/b` and only then removing
    /// `a`'s now-stale prefix would incorrectly wipe out `a/b`'s just-
    /// written materialized row too, since `a/b` is nested under `a`.
    #[test]
    fn file_to_directory_transition_in_the_same_batch_persists_the_new_nested_path() {
        let tmp = git_repo();
        let repo = repository(tmp.path());

        let a_entry = track(&repo, "a", b"old");
        let setup = vec![SyncAction::materialize(a_entry)];
        apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            setup,
        )
        .unwrap();

        // Replace desired state while retaining the old materialized row for
        // the batch's removal action; the desired lock itself must be valid.
        repo.publish_lock_fixture(&gat_core::lock::Lock::default())
            .unwrap();
        let ab_entry = track(&repo, "a/b", b"new");
        let plan = vec![
            SyncAction::remove(gat_core::lexical_path::GatPath::parse_canonical("a").unwrap()),
            SyncAction::materialize(ab_entry),
        ];
        apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            plan,
        )
        .unwrap();

        assert_eq!(std::fs::read(tmp.path().join("a/b")).unwrap(), b"new");
        let materialized = crate::repository_mutation::load_materialized_for_test(&repo).unwrap();
        assert!(
            materialized.entries.iter().any(|e| e.path == "a/b"),
            "a/b's materialized state must survive being queued in the same batch as a \
             prefix-removal of its former sibling file `a`"
        );
        assert!(
            !materialized.entries.iter().any(|e| e.path == "a"),
            "the old file `a` must no longer be materialized"
        );
    }

    /// The reverse transition: `a/b` (an old materialized nested file)
    /// gives way to `a` (a new desired path at its
    /// parent directory). The removal of the whole `a/` prefix must be
    /// applied before the new `a` file's upsert within the same batch,
    /// or the upsert could be clobbered by a removal ordered after it.
    #[test]
    fn directory_to_file_transition_in_the_same_batch_persists_the_new_file() {
        let tmp = git_repo();
        let repo = repository(tmp.path());

        let ab_entry = track(&repo, "a/b", b"old");
        let setup = vec![SyncAction::materialize(ab_entry)];
        apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            setup,
        )
        .unwrap();

        // Replace desired state while retaining the old materialized row for
        // the batch's removal action; the desired lock itself must be valid.
        repo.publish_lock_fixture(&gat_core::lock::Lock::default())
            .unwrap();
        let a_entry = track(&repo, "a", b"new");
        let plan = vec![
            SyncAction::remove(gat_core::lexical_path::GatPath::parse_canonical("a/b").unwrap()),
            SyncAction::materialize(a_entry),
        ];
        apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            plan,
        )
        .unwrap();

        assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"new");
        assert!(!tmp.path().join("a.gat-tmp").exists());
        let materialized = crate::repository_mutation::load_materialized_for_test(&repo).unwrap();
        assert!(
            materialized.entries.iter().any(|e| e.path == "a"),
            "the new file `a` must be materialized"
        );
        assert!(
            !materialized.entries.iter().any(|e| e.path == "a/b"),
            "the old nested file `a/b` must no longer be materialized"
        );
    }

    /// Validation plans a dropped path whose file is already gone as
    /// `Forget`, so a file created there between planning and execution is
    /// never unlinked; only the stale row is dropped.
    #[test]
    fn a_file_created_after_planning_a_forgotten_path_survives_execution() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a.bin", b"managed");
        sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
        untrack(&repo, "a.bin");

        let planned = super::super::plan::plan(
            &repo,
            &gat_core::selection::Selection::root(),
            ReconciliationPolicy::default(),
        )
        .unwrap();
        assert_eq!(
            planned.actions,
            [SyncAction::Forget(
                GatPath::parse_canonical("a.bin").unwrap()
            )]
        );
        std::fs::write(tmp.path().join("a.bin"), b"created after planning").unwrap();

        let outcome = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &gat_core::config::MaterializationMode::Copy.into(),
            planned.actions,
        )
        .unwrap();

        assert_eq!(outcome.removed, 1);
        assert_eq!(
            std::fs::read(tmp.path().join("a.bin")).unwrap(),
            b"created after planning"
        );
        assert!(materialized_row(&repo, "a.bin").is_none());
    }

    #[test]
    fn an_early_alias_retirement_does_not_close_a_pending_subtree() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let child = track(&repo, "AA/child", b"one");
        let old = track(&repo, "aa-", b"two");
        sync(&repo, &SyncOptions::default()).unwrap();

        // Drive the same decisions on case-sensitive test volumes. The
        // child of AA- sorts before AA/child, but aa- sorts after both.
        let path = |name| GatPath::parse_canonical(name).unwrap();
        let reconcile = |sink: &mut dyn PlanSink| {
            let mut target = super::super::PlanTarget {
                force: false,
                sink,
                progress: None,
            };
            target
                .action(SyncAction::materialize(Entry {
                    path: path("AA"),
                    oid: child.oid,
                }))
                .unwrap();
            target
                .retire_alias(&path("AA-"), Some(SyncAction::remove(old.path.clone())))
                .unwrap();
            target
                .action(SyncAction::materialize(Entry {
                    path: path("AA-/child"),
                    oid: old.oid,
                }))
                .unwrap();
            target
                .action(SyncAction::remove(child.path.clone()))
                .unwrap();
        };
        let mut preview = DryRunPlanSink::new(&repo);
        reconcile(&mut preview);
        let preview = preview.finish().unwrap();

        let cache = repo.resolved_cache_root().unwrap().open_client();
        let mode = gat_core::config::MaterializationMode::Copy.into();
        let mut outcome = SyncOutcome::default();
        let reader = StateStore::open(repo.layout()).unwrap();
        let spellings = gat_io::CheckoutSpellings::new(&reader, None);
        let mut sink = ExecutePlanSink::new(&repo, &cache, &mode, &spellings, &mut outcome);
        reconcile(&mut sink);
        sink.finish(Ok(())).unwrap();
        for result in [preview, outcome] {
            assert!(result.is_clean(), "{result:?}");
            assert_eq!((result.removed, result.materialized), (2, 2));
        }
        assert_eq!(std::fs::read(tmp.path().join("AA")).unwrap(), b"one");
        assert_eq!(std::fs::read(tmp.path().join("AA-/child")).unwrap(), b"two");
    }

    /// Execution retries a directory-obstructed publication as soon as the
    /// stream leaves its directory's subtree, after committing the removals
    /// beneath it, so no more than one is held however many siblings a
    /// directory obstructs.
    #[test]
    fn directory_obstructed_publications_are_held_only_while_their_subtree_streams() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let entry = |path: &str| Entry {
            path: GatPath::parse_canonical(path).unwrap(),
            oid: ingest(&repo, b"data".as_slice()).oid,
        };
        std::fs::create_dir(tmp.path().join("a")).unwrap();
        std::fs::write(tmp.path().join("a/b"), b"managed").unwrap();
        record_materialized(&repo, &[entry("a/b")]).unwrap();
        let siblings = 64;
        for i in 0..siblings {
            let dir = tmp.path().join(format!("d{i:03}"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("user"), b"user data").unwrap();
        }
        let cache = repo.resolved_cache_root().unwrap().open_client();
        let mode = gat_core::config::MaterializationMode::Copy.into();
        let mut outcome = SyncOutcome::default();
        let reader = StateStore::open(repo.layout()).unwrap();
        let spellings = gat_io::CheckoutSpellings::new(&reader, None);
        let mut sink = ExecutePlanSink::new(&repo, &cache, &mode, &spellings, &mut outcome);

        sink.action(SyncAction::materialize(entry("a"))).unwrap();
        sink.action(SyncAction::remove(GatPath::parse_canonical("a/b").unwrap()))
            .unwrap();
        assert_eq!(sink.held.len(), 1, "removals beneath `a` may still stream");
        sink.action(SyncAction::materialize(entry("b"))).unwrap();
        assert!(sink.held.is_empty());
        assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"data");
        assert!(
            materialized_row(&repo, "a/b").is_none(),
            "the removal is committed before the retry publishes over it"
        );
        for i in 0..siblings {
            sink.action(SyncAction::materialize(entry(&format!("d{i:03}"))))
                .unwrap();
            assert_eq!(sink.held.len(), 1);
        }

        sink.finish(Ok(())).unwrap();
        assert_eq!((outcome.materialized, outcome.removed), (2, 1));
        let expected: Vec<_> = (0..siblings)
            .map(|i| {
                (
                    GatPath::parse_canonical(&format!("d{i:03}")).unwrap(),
                    Obstruction::Directory,
                )
            })
            .collect();
        assert_eq!(outcome.obstructed, expected);
        assert_eq!(materialized_paths(&repo), ["a", "b"]);
    }

    #[test]
    fn pre_existing_destination_is_restored_if_materialization_fails() {
        // A destination approved for overwriting must survive when every
        // configured materialization strategy fails.
        let tmp = git_repo();
        let repo = repository(tmp.path());
        // Use hardlink-only so there is exactly one mode to fail.
        set_strategy(&repo, "hardlink");
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        let ingested = ingest(&repo, &b"desired content"[..]);
        lock.upsert(GatPath::parse_canonical("a.bin").unwrap(), ingested.oid);
        repo.publish_lock_fixture(&lock).unwrap();
        std::fs::write(tmp.path().join("a.bin"), b"pre-existing content").unwrap();

        // Plan while the object is still in the cache: the plan emits a publication.
        let plan = crate::workspace::sync::plan::plan_with_force(
            &repo,
            &gat_core::selection::Selection::root(),
            ReconciliationPolicy::TrustState,
            true,
        )
        .unwrap();
        assert_eq!(plan.actions.len(), 1);

        // Remove the cached object so every materialize mode fails at execute time.
        let obj_path = repo
            .resolved_cache_root()
            .unwrap()
            .object_path_for_test(&ingested.oid);
        std::fs::remove_file(&obj_path).unwrap();

        let result = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            plan.actions,
        );
        assert!(
            result.is_err(),
            "expected execute to fail when cache object is missing"
        );

        // The pre-existing file must have been restored.
        assert_eq!(
            std::fs::read(tmp.path().join("a.bin")).unwrap(),
            b"pre-existing content",
            "pre-existing file must be restored after failed materialization"
        );
    }
}
