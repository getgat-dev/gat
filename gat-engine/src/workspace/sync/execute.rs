//! Applying classified [`super::SyncAction`]s: materializing/
//! replacing/removing worktree files through [`gat_io::WorktreeClient`]'s
//! confinement boundary, tallying
//! [`super::SyncOutcome`], updating materialized state, and refreshing
//! Gat's managed `.gitignore` block.
//!
//! Preview and execution use separate sinks. They consume the same
//! resolved decisions and share outcome accounting; only the execution sink owns worktree and state
//! persistence capabilities.

use super::{
    Obstruction, PathDisposition, Publication, PublishKind, Result, SyncAction, SyncError,
    SyncOutcome, Unresolved, may_contain_later,
};
use crate::repository::Repository as Repo;
use gat_core::lexical_path::GatPath;
use gat_io::{
    CacheClient, RemovalReceipt, StateMutation, StateStore, WorktreeClient,
    WorktreeMaterialization as Materialization, WorktreeObstruction, WorktreeRetirement,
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
    /// empty. Pruning runs *after* the state commit: a pruning failure
    /// can only ever leave a harmless empty directory behind, never make
    /// materialized state claim a removed file is still present.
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
            worktree.prune(&removed)?;
        }
        Ok(())
    }
}

/// Combines an action failure (`primary`, always returned to the caller as
/// the main error) with whatever a subsequent best-effort
/// [`PendingBatch::flush`] attempt produced. A flush failure here can only
/// ever mean an already-applied state mutation didn't get durably
/// committed, or a now-empty directory didn't get pruned -- strictly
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

/// Retain an unresolved path in the outcome list that reports it.
pub(super) fn record_unresolved(
    outcome: &mut SyncOutcome,
    unresolved: Unresolved,
) -> PathDisposition {
    match unresolved {
        Unresolved::MissingObject { path, oid } => {
            outcome.missing.push((path, oid));
            PathDisposition::Missing
        }
        Unresolved::Corrupted { path, oid } => {
            outcome.corrupted.push((path, oid));
            PathDisposition::Corrupted
        }
        Unresolved::Conflict(path) => {
            outcome.conflicts.push(path);
            PathDisposition::Complete
        }
    }
}

const fn record_publication(outcome: &mut SyncOutcome, publication: &Publication) {
    match publication.kind {
        PublishKind::Materialize => outcome.materialized += 1,
        PublishKind::Replace => outcome.replaced += 1,
        PublishKind::Rematerialize => outcome.rematerialized += 1,
    }
}

/// Record a publication that stays blocked once nothing more can clear it.
fn record_obstruction(outcome: &mut SyncOutcome, path: &GatPath, obstruction: Obstruction) {
    outcome.obstructed.push((path.clone(), obstruction));
}

/// Deferred publications, local retries and preview replays can all
/// report earlier paths after the ordered pass has advanced.
fn sort_unresolved(outcome: &mut SyncOutcome) {
    outcome.missing.sort_unstable();
    outcome.corrupted.sort_unstable();
    outcome.conflicts.sort_unstable();
    outcome
        .obstructed
        .sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
}

/// Whether `path` lies strictly beneath `ancestor`.
fn is_beneath(path: &GatPath, ancestor: &GatPath) -> bool {
    path != ancestor && path.is_or_under(ancestor)
}

/// A preview publication a directory obstructs, with the planned removals
/// beneath that directory seen so far.
struct BlockedPreview {
    publication: Publication,
    removed: Vec<GatPath>,
}

/// Preview sink with read-only worktree access and no persistence. Actions are
/// tallied as they stream past, retaining only the unresolved paths needed by
/// the report.
///
/// A publication is previewed against what execution would find after this
/// plan's earlier actions:
///
/// - Nothing in the way, or a non-directory ancestor that a planned removal
///   deletes first (a file giving way to a directory), counts as published.
///   The removal is checked on disk because `--trust-state` plans it without
///   looking: a directory, or a file beneath a non-directory, is not deleted.
///   A [`SyncAction::Forget`] deletes nothing and is not consulted.
/// - Any other non-directory ancestor is reported as obstructed.
/// - A directory at the path is decided once the stream leaves its subtree,
///   as execution retries it: it clears, and the path counts as published,
///   only when every entry beneath it is a file this plan removes and pruning
///   then reaches every directory level (see
///   [`WorktreeClient::directory_clears`]). Without any planned removal
///   beneath it, nothing can clear it, so it is reported as obstructed
///   without reading the directory, exactly as execution reports it.
///
/// Retained memory: planned removals that may still be an ancestor of a later
/// path, bounded by the latest path's length; and, for each directory-blocked
/// publication whose subtree has not streamed past (a chain of ancestors,
/// bounded by path length), every planned removal beneath it. That last set
/// is O(removals beneath the blocked path): replacing a directory of N
/// tracked files with one file retains N paths until the subtree is decided.
pub(crate) struct DryRunPlanSink<'a> {
    worktree: WorktreeClient<'a>,
    checkout: gat_io::WorktreeCheckout<'a>,
    /// Planned removals that may still be an ancestor of a later path. Each
    /// remains a prefix of the latest path, so these are bounded by its
    /// length.
    removed: Vec<GatPath>,
    /// Directory-obstructed publications whose subtree has not yet streamed
    /// past; bounded by path length for the same reason.
    blocked: Vec<BlockedPreview>,
    outcome: SyncOutcome,
}

impl<'a> DryRunPlanSink<'a> {
    pub(crate) fn new(repo: &'a Repo) -> Self {
        Self {
            worktree: repo.worktree_client(),
            checkout: repo.worktree_client().checkout(),
            removed: Vec::new(),
            blocked: Vec::new(),
            outcome: SyncOutcome {
                dry_run: true,
                ..Default::default()
            },
        }
    }

    pub(super) fn with_spellings(mut self, names: &'a gat_io::CheckoutSpellings<'a>) -> Self {
        self.checkout = self.checkout.with_spellings(names);
        self
    }

    /// The tallied preview. The caller fills in the `.gitignore` fields.
    ///
    /// # Errors
    ///
    /// Fails when a still-blocked directory cannot be inspected.
    pub(crate) fn finish(mut self) -> Result<SyncOutcome> {
        for blocked in std::mem::take(&mut self.blocked) {
            self.decide(blocked)?;
        }
        sort_unresolved(&mut self.outcome);
        Ok(self.outcome)
    }

    fn decide(&mut self, blocked: BlockedPreview) -> Result<()> {
        let path = blocked.publication.path();
        if self.worktree.directory_clears(path, &blocked.removed)? {
            record_publication(&mut self.outcome, &blocked.publication);
        } else {
            record_obstruction(&mut self.outcome, path, Obstruction::Directory);
        }
        Ok(())
    }

    fn preview_publication(&mut self, publication: Publication) -> Result<()> {
        let path = publication.path();
        // An absent destination has no physical alias to take over.
        if publication.kind != PublishKind::Materialize {
            self.outcome.removed += self.checkout.preview_retirements(path)?;
        }
        if publication
            .guard
            .is_some_and(gat_io::WorktreeGuard::observed_file)
        {
            record_publication(&mut self.outcome, &publication);
            return Ok(());
        }
        // A planned ancestor removal with nothing in its way is a file that
        // execution unlinks first, or already absent; either way nothing
        // remains beneath it. One that is a directory or lies beneath a
        // non-directory is a no-op, leaving the path's obstruction as it is.
        for removed in self
            .removed
            .iter()
            .filter(|removed| is_beneath(path, removed))
        {
            if self.worktree.obstruction(removed)?.is_none() {
                record_publication(&mut self.outcome, &publication);
                return Ok(());
            }
        }
        match self.worktree.obstruction(path)? {
            None => record_publication(&mut self.outcome, &publication),
            Some(WorktreeObstruction::Ancestor) => {
                record_obstruction(&mut self.outcome, path, Obstruction::Ancestor);
            }
            Some(WorktreeObstruction::Directory) => self.blocked.push(BlockedPreview {
                publication,
                removed: Vec::new(),
            }),
        }
        Ok(())
    }
}

impl super::PlanSink for DryRunPlanSink<'_> {
    fn retiring_alias(&mut self, parent: &GatPath) {
        self.removed.push(parent.clone());
    }

    fn recovered(&mut self, count: usize) {
        self.outcome.recovered += count;
    }

    /// Drop retained paths the stream has left behind, deciding blocked
    /// publications whose subtree is now complete.
    fn advance(&mut self, path: &GatPath) -> Result<()> {
        self.removed
            .retain(|removed| may_contain_later(removed, path));
        if self
            .blocked
            .iter()
            .all(|blocked| may_contain_later(blocked.publication.path(), path))
        {
            return Ok(());
        }
        let (open, done): (Vec<_>, Vec<_>) = std::mem::take(&mut self.blocked)
            .into_iter()
            .partition(|blocked| may_contain_later(blocked.publication.path(), path));
        self.blocked = open;
        for blocked in done {
            self.decide(blocked)?;
        }
        Ok(())
    }

    fn apply(&mut self, action: SyncAction) -> Result<PathDisposition> {
        match action {
            SyncAction::Publish(publication) => self.preview_publication(publication)?,
            SyncAction::Remove { path, .. } => {
                if self.checkout.delegates_retirement(&path)? {
                    return Ok(PathDisposition::Complete);
                }
                for blocked in &mut self.blocked {
                    if is_beneath(&path, blocked.publication.path()) {
                        blocked.removed.push(path.clone());
                    }
                }
                self.removed.push(path);
                self.outcome.removed += 1;
            }
            SyncAction::Forget(_) => self.outcome.removed += 1,
            SyncAction::Unresolved(unresolved) => {
                record_unresolved(&mut self.outcome, unresolved);
            }
        }
        Ok(PathDisposition::Complete)
    }

    fn unchanged(&mut self, refresh: Option<StateMutation>) -> Result<()> {
        if let Some(path) = refresh.as_ref().and_then(StateMutation::claimed_path) {
            self.outcome.removed += self.checkout.preview_retirements(path)?;
        }
        Ok(())
    }
}

/// Execution boundary for both streamed decisions and collected plans. Successful
/// mutations and stat refreshes share one ordered, bounded persistence batch.
/// Drive the producer through [`Self::run`] so every exit flushes pending state.
pub(crate) struct ExecutePlanSink<'a> {
    worktree: WorktreeClient<'a>,
    cache: &'a CacheClient,
    mode: &'a gat_core::config::MaterializationStrategy,
    spellings: &'a gat_io::CheckoutSpellings<'a>,
    store: &'a mut StateStore,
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
    pub(crate) fn new(
        repo: &'a Repo,
        cache: &'a CacheClient,
        mode: &'a gat_core::config::MaterializationStrategy,
        spellings: &'a gat_io::CheckoutSpellings<'a>,
        store: &'a mut StateStore,
        outcome: &'a mut SyncOutcome,
    ) -> Self {
        Self {
            worktree: repo.worktree_client(),
            cache,
            mode,
            spellings,
            store,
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
        sort_unresolved(self.outcome);
        match result {
            Ok(value) => {
                self.flush_pending()?;
                self.checkout.finish_aliases(self.store).map(|()| value)
            }
            Err(primary) if self.flush_failed => Err(primary),
            Err(primary) => Err(flush_after_failure(primary, self.flush_pending())),
        }
    }
}

impl ExecutePlanSink<'_> {
    fn apply_action(&mut self, action: SyncAction) -> Result<PathDisposition> {
        match action {
            SyncAction::Publish(publication) => match self.publish(&publication)? {
                None => {}
                // Removals streaming later may still empty the directory.
                Some(WorktreeObstruction::Directory) => self.held.push(publication),
                // An ancestor's removal streams before its descendants, so a
                // non-directory still in the way is not gat's to remove.
                Some(obstruction @ WorktreeObstruction::Ancestor) => record_obstruction(
                    self.outcome,
                    publication.path(),
                    Obstruction::from_worktree(obstruction),
                ),
            },
            SyncAction::Remove { path, guard } => {
                // Trusted checkouts do not run the planner's worktree probes.
                let retirement = match self.checkout.retire(self.cache, &path, guard) {
                    Err(error)
                        if self.worktree.stale_descendant(
                            &error,
                            self.cache,
                            self.spellings,
                        )? =>
                    {
                        WorktreeRetirement::Retired(None)
                    }
                    result => result?,
                };
                match retirement {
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
                }
            }
            SyncAction::Forget(path) => {
                self.pending
                    .push_removal(StateMutation::remove_exact(path), None, self.outcome);
            }
            SyncAction::Unresolved(unresolved) => {
                return Ok(record_unresolved(self.outcome, unresolved));
            }
        }
        Ok(PathDisposition::Complete)
    }

    /// Publish `publication`, recording it once published. Returns what left
    /// its destination in place instead.
    fn publish(&mut self, publication: &Publication) -> Result<Option<WorktreeObstruction>> {
        #[cfg(any(test, feature = "test-support"))]
        if publication.kind == PublishKind::Rematerialize {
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
                record_publication(self.outcome, publication);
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
            if let Some(obstruction) = self.publish(&publication)? {
                record_obstruction(
                    self.outcome,
                    publication.path(),
                    Obstruction::from_worktree(obstruction),
                );
            }
            self.flush_if_full()?;
        }
        Ok(())
    }

    fn flush_pending(&mut self) -> Result<()> {
        let result = self.pending.flush(
            self.store,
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
        let disposition = self.apply_action(action)?;
        self.flush_if_full()?;
        Ok(disposition)
    }

    fn unchanged(&mut self, refresh: Option<StateMutation>) -> Result<()> {
        let Some(refresh) = refresh else {
            return Ok(());
        };
        self.pending.ops.push(refresh);
        self.flush_if_full()
    }
}

/// Feed collected actions through the same execution boundary as streaming
/// plans. `.gitignore` is reconciled separately by the caller.
#[cfg(test)]
pub(crate) fn apply_actions(
    repo: &Repo,
    cache: &CacheClient,
    mode: &gat_core::config::MaterializationStrategy,
    store: &mut StateStore,
    actions: Vec<SyncAction>,
) -> Result<SyncOutcome> {
    use super::PlanSink as _;

    let mut outcome = SyncOutcome::default();
    ExecutePlanSink::new(
        repo,
        cache,
        mode,
        &gat_io::CheckoutSpellings::new(&StateStore::open(repo.layout())?, None),
        store,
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

/// Test-only instrumentation: counts actual rematerialization
/// executions, independent of [`SyncOutcome::rematerialized`] (which only
/// ever reflects the single sync pass that produced it). A
/// `--repair --rematerialize` run performs
/// exactly `N` real rematerializations, not `2N`, even though repair
/// orchestration may run
/// `sync_from_snapshot` more than once.
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_support {
    use std::cell::Cell;

    thread_local! {
        static DO_REMATERIALIZE_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn record_do_rematerialize_call() {
        DO_REMATERIALIZE_CALLS.with(|c| c.set(c.get() + 1));
    }

    pub(crate) fn do_rematerialize_calls() -> usize {
        DO_REMATERIALIZE_CALLS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StateFailureKind;
    use crate::repository_mutation::record_materialized_for_test as record_materialized;
    use crate::test_harness::git_repo;
    use crate::test_harness::repository;
    #[cfg(unix)]
    use crate::workspace::sync::WorktreePathFailureKind;
    use crate::workspace::sync::test_fixtures::{
        edit_preserving_stat, ingest, set_strategy, track, untrack,
    };
    use crate::workspace::sync::{
        PlanSink, SyncErrorKind, SyncOptions, Validation, sync, sync_with_limits,
    };
    use gat_core::lock::Entry;
    use gat_core::lock::Lock;
    use gat_io::StateStore;
    use gat_io::{hash_file_call_count, with_exclusive_hash_file_call_count};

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
                    let outcome = sync(
                        &repo,
                        &SyncOptions {
                            policy: crate::ReconciliationPolicy::Validate {
                                rematerialize: intent == "rematerialize",
                            },
                            force,
                            dry_run,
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

        let mut store = StateStore::open(repo.layout()).unwrap();
        let executed = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &gat_core::config::MaterializationMode::Copy.into(),
            &mut store,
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
            let mut store = StateStore::open(repo.layout()).unwrap();
            let mut outcome = SyncOutcome::default();
            let reader = StateStore::open(repo.layout()).unwrap();
            let spellings = gat_io::CheckoutSpellings::new(&reader, None);
            let mut sink =
                ExecutePlanSink::new(&repo, &cache, &mode, &spellings, &mut store, &mut outcome);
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

    fn materialized_row(repo: &Repo, path: &str) -> Option<gat_io::MaterializedRow> {
        StateStore::open(repo.layout())
            .unwrap()
            .load_all_raw()
            .unwrap()
            .into_iter()
            .find(|row| row.path() == path)
    }

    fn materialized_has_proof(repo: &Repo, path: &str) -> bool {
        materialized_row(repo, path)
            .as_ref()
            .is_some_and(gat_io::state_materialized_row_has_proof_for_test)
    }

    fn clear_materialized_stat(root: &std::path::Path, path: &str) {
        gat_io::state_test_support::clear_materialized_proof(
            &root.join(".gat/state/state.sqlite3"),
            path,
        );
    }

    #[test]
    fn edits_between_validation_and_retirement_need_force() {
        for force in [false, true] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, "copy");
            let entry = track(&repo, "retired", b"managed");
            sync(&repo, &SyncOptions::default()).unwrap();
            untrack(&repo, "retired");
            let planned = super::super::plan::plan_with_force(
                &repo,
                &gat_core::selection::Selection::root(),
                Validation::Validate,
                force,
            )
            .unwrap();
            let file = tmp.path().join("retired");
            std::fs::write(&file, b"concurrent edit").unwrap();

            let mut store = StateStore::open(repo.layout()).unwrap();
            let result = apply_actions(
                &repo,
                &repo.resolved_cache_root().unwrap().open_client(),
                &Default::default(),
                &mut store,
                planned.actions,
            )
            .unwrap();
            assert_eq!(result.removed, usize::from(force));
            if force {
                assert!(result.is_clean());
                assert!(!file.exists());
                assert!(materialized_paths(&repo).is_empty());
            } else {
                assert_eq!(result.conflicts, [entry.path]);
                assert_eq!(std::fs::read(file).unwrap(), b"concurrent edit");
                assert_eq!(materialized_paths(&repo), ["retired"]);
            }
        }
    }

    fn scoped_to(path: &str) -> SyncOptions {
        SyncOptions {
            selection: gat_core::selection::Selection::from_scope_patterns(
                gat_core::lexical_path::GatSubpath::normalize(path).unwrap(),
                Vec::new(),
                Vec::new(),
            ),
            ..Default::default()
        }
    }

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
                let result =
                    previewed_sync(&repo, &opts, crate::limits::ExecutionLimits::tiny(), new);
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
            let result =
                previewed_sync(&repo, &SyncOptions::default(), Default::default(), "edited");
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

    fn evict(repo: &Repo, entry: &Entry) -> std::path::PathBuf {
        let root = repo.resolved_cache_root().unwrap();
        root.make_object_writable_for_test(&entry.oid).unwrap();
        let object = root.object_path_for_test(&entry.oid);
        std::fs::remove_file(&object).unwrap();
        object
    }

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
            let outcome = sync(
                &repo,
                &SyncOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .unwrap();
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
            let result = sync_with_limits(
                &repo,
                &SyncOptions {
                    dry_run: true,
                    ..Default::default()
                },
                limits,
            )
            .unwrap();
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
                let outcome = sync_with_limits(
                    &repo,
                    &SyncOptions {
                        dry_run,
                        ..Default::default()
                    },
                    limits,
                )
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
            let result = sync_with_limits(
                &repo,
                &SyncOptions {
                    dry_run,
                    ..Default::default()
                },
                limits,
            )
            .unwrap();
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
                .install(|| {
                    sync(
                        &repo,
                        &SyncOptions {
                            dry_run,
                            ..Default::default()
                        },
                    )
                })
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
        let _independent =
            gat_io::cache_race_test_hooks::install(tmp.path().join("z"), move |_| {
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
            let scoped = sync_with_limits(
                &repo,
                &SyncOptions {
                    selection: selected,
                    ..Default::default()
                },
                limits,
            )
            .unwrap();
            assert_eq!(scoped.missing.len(), 1);
            assert_eq!(scoped.recovered, 0);
            assert!(!object.exists());

            for dry_run in [true, false] {
                let before = gat_io::worktree_test_support::status_probes();
                let result = sync_with_limits(
                    &repo,
                    &SyncOptions {
                        dry_run,
                        ..Default::default()
                    },
                    limits,
                )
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
                let outcome = sync(
                    &repo,
                    &SyncOptions {
                        force,
                        dry_run,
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

    /// A warm, clean default (`Validation::Validate`) sync reuses each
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

        let outcome = sync(
            &repo,
            &SyncOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();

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

        let outcome = sync(
            &repo,
            &SyncOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();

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
            let outcome = sync(
                &repo,
                &SyncOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .unwrap();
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
                kind: WorktreePathFailureKind::OutsideRepository,
                path: Some("link/out.bin".to_string()),
            },
            "expected symlink-ancestor rejection"
        );
        assert!(
            !outside.path().join("out.bin").exists(),
            "sync must not write outside the repository via symlinked parent"
        );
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
        let mut store = StateStore::open_if_exists(repo.layout()).unwrap().unwrap();
        let cache = repo.resolved_cache_root().unwrap().open_client();
        let mut outcome = SyncOutcome::default();
        let error = ExecutePlanSink::new(
            &repo,
            &cache,
            &Default::default(),
            &gat_io::CheckoutSpellings::new(&StateStore::open(repo.layout()).unwrap(), None),
            &mut store,
            &mut outcome,
        )
        .run(|sink| {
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
        let mut store = StateStore::open(repo.layout()).unwrap();
        let mut outcome = SyncOutcome::default();
        let error = ExecutePlanSink::new(
            &repo,
            &cache,
            &gat_core::config::MaterializationMode::Copy.into(),
            &gat_io::CheckoutSpellings::new(&StateStore::open(repo.layout()).unwrap(), None),
            &mut store,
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
        let mut store = StateStore::open(repo.layout()).unwrap();
        let err = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            &mut store,
            plan,
        )
        .unwrap_err();
        assert_eq!(
            err.kind(),
            &SyncErrorKind::WorktreePath {
                kind: WorktreePathFailureKind::OutsideRepository,
                path: Some("link/out.bin".to_string()),
            },
            "expected symlink-ancestor rejection"
        );
        drop(store);

        let materialized = crate::repository_mutation::load_materialized_for_test(&repo).unwrap();
        assert!(
            materialized.entries.iter().any(|e| e.path == "ok.bin"),
            "the successful action's state must be flushed even though the plan failed overall"
        );
    }

    /// A pruning failure surfaced by the post-error flush must never
    /// *replace* the original action error: it's strictly secondary (an
    /// already-applied removal's state is still durably committed either
    /// way; only the best-effort empty-directory cleanup didn't happen).
    #[cfg(unix)]
    #[test]
    fn a_pruning_failure_during_the_error_path_flush_does_not_mask_the_original_action_error() {
        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        use crate::workspace::sync::error::FlushFailureComposite;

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
        // fails with a real (non-benign) permission error instead of just
        // finding "a" already empty.
        let mut perms = std::fs::metadata(tmp.path()).unwrap().permissions();
        perms.set_mode(0o500);
        std::fs::set_permissions(tmp.path(), perms).unwrap();

        let plan = vec![
            SyncAction::remove(
                gat_core::lexical_path::GatPath::parse_canonical("a/leaf.bin").unwrap(),
            ),
            SyncAction::materialize(bad_entry),
        ];
        let mut store = StateStore::open(repo.layout()).unwrap();
        let err = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            &mut store,
            plan,
        )
        .unwrap_err();
        drop(store);

        let mut perms = std::fs::metadata(tmp.path()).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(tmp.path(), perms).unwrap();

        let composite = std::error::Error::source(&err)
            .and_then(|source| source.downcast_ref::<FlushFailureComposite>())
            .expect("the flush composite should retain both failures");
        assert_eq!(
            composite.primary.kind(),
            &SyncErrorKind::WorktreePath {
                kind: WorktreePathFailureKind::OutsideRepository,
                path: Some("link/out.bin".to_string()),
            },
            "the original action failure must remain identifiable"
        );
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
        let mut store = StateStore::open(repo.layout()).unwrap();
        let setup = vec![SyncAction::materialize(a_entry)];
        apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            &mut store,
            setup,
        )
        .unwrap();
        drop(store);

        // Replace desired state while retaining the old materialized row for
        // the batch's removal action; the desired lock itself must be valid.
        repo.publish_lock_fixture(&gat_core::lock::Lock::default())
            .unwrap();
        let ab_entry = track(&repo, "a/b", b"new");
        let plan = vec![
            SyncAction::remove(gat_core::lexical_path::GatPath::parse_canonical("a").unwrap()),
            SyncAction::materialize(ab_entry),
        ];
        let mut store = StateStore::open(repo.layout()).unwrap();
        apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            &mut store,
            plan,
        )
        .unwrap();
        drop(store);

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
        let mut store = StateStore::open(repo.layout()).unwrap();
        let setup = vec![SyncAction::materialize(ab_entry)];
        apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            &mut store,
            setup,
        )
        .unwrap();
        drop(store);

        // Replace desired state while retaining the old materialized row for
        // the batch's removal action; the desired lock itself must be valid.
        repo.publish_lock_fixture(&gat_core::lock::Lock::default())
            .unwrap();
        let a_entry = track(&repo, "a", b"new");
        let plan = vec![
            SyncAction::remove(gat_core::lexical_path::GatPath::parse_canonical("a/b").unwrap()),
            SyncAction::materialize(a_entry),
        ];
        let mut store = StateStore::open(repo.layout()).unwrap();
        apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            &mut store,
            plan,
        )
        .unwrap();
        drop(store);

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

    fn both_policies() -> [crate::ReconciliationPolicy; 2] {
        [
            crate::ReconciliationPolicy::default(),
            crate::ReconciliationPolicy::TrustState,
        ]
    }

    /// Both policies with production windows, which plan a whole transition
    /// before applying it, and with one-row windows, which apply each action
    /// before planning the next path and split removals from publications.
    fn transition_cases()
    -> impl Iterator<Item = (crate::ReconciliationPolicy, crate::limits::ExecutionLimits)> {
        let mut one_row = crate::limits::ExecutionLimits::tiny();
        one_row.sync.dirty_window = std::num::NonZeroUsize::MIN;
        one_row.sync.merge_window = std::num::NonZeroUsize::MIN;
        both_policies().into_iter().flat_map(move |policy| {
            [crate::limits::ExecutionLimits::default(), one_row].map(|limits| (policy, limits))
        })
    }

    fn materialized_paths(repo: &Repo) -> Vec<String> {
        crate::repository_mutation::load_materialized_for_test(repo)
            .unwrap()
            .entries
            .iter()
            .map(|entry| entry.path.to_string())
            .collect()
    }

    fn obstructed(entries: &[(&str, Obstruction)]) -> Vec<(GatPath, Obstruction)> {
        entries
            .iter()
            .map(|(path, obstruction)| (GatPath::parse_canonical(path).unwrap(), *obstruction))
            .collect()
    }

    /// Previews `opts`, executes them, and requires the preview to have
    /// predicted every count and unresolved path.
    fn previewed_sync(
        repo: &Repo,
        opts: &SyncOptions,
        limits: crate::limits::ExecutionLimits,
        context: &str,
    ) -> SyncOutcome {
        let preview = sync_with_limits(
            repo,
            &SyncOptions {
                dry_run: true,
                ..opts.clone()
            },
            limits,
        )
        .unwrap();
        let executed = sync_with_limits(repo, opts, limits).unwrap();
        let summary = |outcome: &SyncOutcome| {
            (
                outcome.materialized,
                outcome.replaced,
                outcome.rematerialized,
                outcome.removed,
                outcome.recovered,
                outcome.missing.clone(),
                outcome.conflicts.clone(),
                outcome.obstructed.clone(),
            )
        };
        assert_eq!(summary(&preview), summary(&executed), "{context}");
        executed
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
            let preview = sync(
                &repo,
                &SyncOptions {
                    dry_run: true,
                    ..opts.clone()
                },
            );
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
            let preview = sync(
                &repo,
                &SyncOptions {
                    dry_run: true,
                    ..opts
                },
            )
            .unwrap();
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
                crate::limits::ExecutionLimits::for_test(8, 8, 2, 8, 4),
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
                for (policy, limits) in transition_cases()
                    .filter(|(policy, _)| policy.validation() == Validation::Validate)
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
            if policy.validation() == Validation::Validate {
                for dry_run in [true, false] {
                    for opts in [
                        SyncOptions::default(),
                        SyncOptions {
                            force: true,
                            ..scoped_to("item/child")
                        },
                    ] {
                        assert!(
                            sync_with_limits(&repo, &SyncOptions { dry_run, ..opts }, limits)
                                .is_err()
                        );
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

    /// A planned removal of an ancestor that is already gone deletes nothing,
    /// so preview checks it on disk: `--trust-state` plans the removal
    /// without looking, and user data that replaced the file still obstructs.
    #[test]
    fn preview_checks_that_an_ancestor_removal_deletes_a_file() {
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
                    let context =
                        format!("{policy:?}/{:?}/force={force}/{replacement}", limits.sync);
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
            Validation::Validate,
        )
        .unwrap();
        assert_eq!(
            planned.actions,
            [SyncAction::Forget(
                GatPath::parse_canonical("a.bin").unwrap()
            )]
        );
        std::fs::write(tmp.path().join("a.bin"), b"created after planning").unwrap();

        let mut store = StateStore::open(repo.layout()).unwrap();
        let outcome = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &gat_core::config::MaterializationMode::Copy.into(),
            &mut store,
            planned.actions,
        )
        .unwrap();
        drop(store);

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
        let mut store = StateStore::open(repo.layout()).unwrap();
        let mut outcome = SyncOutcome::default();
        let reader = StateStore::open(repo.layout()).unwrap();
        let spellings = gat_io::CheckoutSpellings::new(&reader, None);
        let mut sink =
            ExecutePlanSink::new(&repo, &cache, &mode, &spellings, &mut store, &mut outcome);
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
        let mut store = StateStore::open(repo.layout()).unwrap();
        let mut outcome = SyncOutcome::default();
        let reader = StateStore::open(repo.layout()).unwrap();
        let spellings = gat_io::CheckoutSpellings::new(&reader, None);
        let mut sink =
            ExecutePlanSink::new(&repo, &cache, &mode, &spellings, &mut store, &mut outcome);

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
                kind: WorktreePathFailureKind::OutsideRepository,
                path: Some("link/victim.bin".to_string()),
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

    #[test]
    fn pre_existing_destination_is_restored_if_materialization_fails() {
        // A destination that appeared after planning must survive when every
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

        // Plan while the object is still in the cache: the plan emits Materialize.
        let plan = crate::workspace::sync::plan::plan(
            &repo,
            &gat_core::selection::Selection::root(),
            Validation::TrustState,
        )
        .unwrap();
        assert_eq!(plan.actions.len(), 1);

        // Remove the cached object so every materialize mode fails at execute time.
        let obj_path = repo
            .resolved_cache_root()
            .unwrap()
            .object_path_for_test(&ingested.oid);
        std::fs::remove_file(&obj_path).unwrap();

        let mut store = gat_io::StateStore::open(repo.layout()).unwrap();
        let result = apply_actions(
            &repo,
            &repo.resolved_cache_root().unwrap().open_client(),
            &Default::default(),
            &mut store,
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
        let outcome = sync(
            &repo,
            &SyncOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();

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
            .remove_exact(&[
                gat_core::lexical_path::GatPath::parse_canonical("a/b/file.bin").unwrap(),
            ])
            .unwrap();

        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert!(outcome.did_nothing());
        assert!(tmp.path().join("a/b").exists());
    }

    /// Distinct from the case above: here the path *is* still materialized
    /// (a real, still-tracked-until-now row) and `Validation::TrustState`
    /// schedules its removal without probing the filesystem first (per
    /// `Validation::TrustState`'s no-stat dirty-row fast path), but the
    /// leaf has already been deleted externally. Removal legitimately
    /// hits `NotFound`: the materialized row is still reconciled away, but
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
        let outcome = sync(
            &repo,
            &SyncOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(outcome.removed, 1);
        assert_eq!(gat_io::worktree_test_support::remove_dir_attempts(), 0);
        assert!(tmp.path().join("a/b/file.bin").exists());
    }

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
        let outcome = sync(
            &repo,
            &SyncOptions {
                policy: crate::ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
                dry_run: true,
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

        let outcome = sync(
            &repo,
            &SyncOptions {
                policy: crate::ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
                dry_run: true,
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
}
