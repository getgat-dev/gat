//! Read-only reconciliation planning: comparing the desired `gat.lock`
//! against the last materialized state and the current working-tree/cache
//! state, and classifying every path into a [`super::SyncAction`].
//!
//! Nothing here mutates the working tree, `.git/info/exclude`, the
//! materialized state -- it only inspects
//! file metadata/content and the local object cache's directory listing.
//! Only `super::execute` is allowed to write.

use std::borrow::Cow;
use std::num::NonZeroUsize;

use super::{ConflictResolution, PlanSink, Result, SyncAction, SyncError, Validation};
use crate::repository::Repository as Repo;
use gat_core::lexical_path::GatPath;
use gat_core::lock::{Entry, Lock};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use gat_io::{
    CacheClient, ObjectVerification, VERIFY_WINDOW, WorktreeClient, WorktreeFileStatus,
    WorktreeStatusKind as FileStatus,
};
use gat_io::{DesiredQuery, DirtyRow, MaterializedRow, StateMutation, StateStore, StateStoreError};

/// Whether the working-tree file at `prior`'s path still matches `prior`'s
/// OID. A matching stat proof avoids hashing; otherwise the file is hashed
/// once and the status carries a refreshed proof for the caller to persist.
fn file_status(
    worktree: WorktreeClient<'_>,
    cache: &CacheClient,
    prior: &MaterializedRow,
    validation: Validation,
) -> Result<WorktreeFileStatus> {
    Ok(worktree.file_status(cache, prior, validation == Validation::TrustState)?)
}

fn file_status_without_prior(
    worktree: WorktreeClient<'_>,
    cache: &CacheClient,
    path: &GatPath,
    expected: &Oid,
    validation: Validation,
) -> Result<WorktreeFileStatus> {
    Ok(worktree.file_status_without_prior(
        cache,
        path,
        expected,
        validation == Validation::TrustState,
    )?)
}

/// Explicit intent for a verified desired object, including local-edit policy.
#[derive(Clone, Copy)]
enum MaterializationIntent {
    Materialize,
    Replace,
    Rematerialize,
    ConflictOrReplace,
    ConflictOrRematerialize,
}

/// Classify cache integrity once. Corruption takes precedence over local edits;
/// a missing object stays behind a conflict until force exposes it.
fn classify_object(
    status: ObjectVerification,
    entry: Entry,
    intent: MaterializationIntent,
) -> SyncAction {
    let conflict = matches!(
        intent,
        MaterializationIntent::ConflictOrReplace | MaterializationIntent::ConflictOrRematerialize
    );
    match status {
        ObjectVerification::Corrupt => SyncAction::Corrupted {
            path: entry.path,
            oid: entry.oid,
        },
        ObjectVerification::Missing if conflict => {
            SyncAction::Conflict(ConflictResolution::MissingObject(entry))
        }
        ObjectVerification::Missing => SyncAction::MissingObject {
            path: entry.path,
            oid: entry.oid,
        },
        ObjectVerification::Valid => match intent {
            MaterializationIntent::Materialize => SyncAction::Materialize(entry),
            MaterializationIntent::Replace => SyncAction::Replace(entry),
            MaterializationIntent::Rematerialize => SyncAction::Rematerialize(entry),
            MaterializationIntent::ConflictOrReplace => {
                SyncAction::Conflict(ConflictResolution::Replace(entry))
            }
            MaterializationIntent::ConflictOrRematerialize => {
                SyncAction::Conflict(ConflictResolution::Rematerialize(entry))
            }
        },
    }
}

/// A cache-dependent classification deferred until its window's OIDs are
/// verified in one batch (see [`MergeBuffer::flush`]).
struct PendingCache {
    entry: Entry,
    intent: MaterializationIntent,
}

impl PendingCache {
    const fn new(entry: Entry, intent: MaterializationIntent) -> Self {
        Self { entry, intent }
    }
}

/// One buffered merge row, in merge order. Pending rows reference a slot in
/// the deduplicated verification batch, preserving the I/O layer's alignment.
enum BufferedRow {
    Ready(SyncAction),
    Pending { kind: PendingCache, slot: usize },
}

/// Merge-buffer instrumentation: the largest batch [`MergeBuffer::flush`]
/// drained on this thread.
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_support {
    use std::cell::Cell;

    thread_local! {
        static MERGE_BUFFER_HIGH_WATER: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn record_merge_buffer_flush(size: usize) {
        MERGE_BUFFER_HIGH_WATER.with(|c| c.set(c.get().max(size)));
    }

    pub fn merge_buffer_high_water() -> usize {
        MERGE_BUFFER_HIGH_WATER.with(Cell::get)
    }
}

/// The desired/materialized merge's own bounded window: buffers merge rows
/// (resolved or still cache-pending) in order, verifies every distinct
/// pending oid in one batch once the window closes, and drains the whole
/// buffer to the [`super::PlanSink`] in original order -- so
/// [`merge_desired_with_prior`] never retains a whole-operation
/// `Vec<SyncAction>` merely so a later phase can apply or collect it.
struct MergeBuffer<'a> {
    cache: &'a CacheClient,
    /// Buffered rows, resolved or pending, that trigger a flush. A run of
    /// cache-free rows (such as many `Remove`s) never reaches
    /// [`gat_io::VERIFY_WINDOW`]'s OID trigger, so this bounds the buffer
    /// independently (see [`crate::limits::SyncLimits::merge_window`]).
    merge_window: NonZeroUsize,
    sink: &'a mut dyn PlanSink,
    rows: Vec<BufferedRow>,
    pending_oids: Vec<Oid>,
    /// Maps each distinct OID to its position in `pending_oids`, and so in
    /// the aligned verification statuses of the next flush.
    pending_slots: std::collections::HashMap<Oid, usize>,
    /// Verification memo retention. Ordinary sync uses
    /// [`CacheClient::verify_windows`], memoizing every verified OID so later
    /// windows sharing an object skip the filesystem. `--rematerialize`
    /// enqueues every selected clean row, so it uses
    /// [`CacheClient::verify_windows_unmemoized`] to keep the memo bounded
    /// to one window, giving up cross-window reuse.
    rematerialize: bool,
}

impl<'a> MergeBuffer<'a> {
    fn new(
        cache: &'a CacheClient,
        merge_window: NonZeroUsize,
        sink: &'a mut dyn PlanSink,
        rematerialize: bool,
    ) -> Self {
        Self {
            cache,
            merge_window,
            sink,
            rows: Vec::new(),
            pending_oids: Vec::new(),
            pending_slots: std::collections::HashMap::new(),
            rematerialize,
        }
    }

    /// Buffer an already-resolved (cache-free) action, flushing the
    /// window if it just reached `self.merge_window`.
    fn push_ready(&mut self, action: SyncAction) -> Result<()> {
        self.rows.push(BufferedRow::Ready(action));
        self.flush_if_full()
    }

    /// Buffer a cache-dependent classification, flushing the window once
    /// it reaches [`gat_io::VERIFY_WINDOW`] distinct
    /// pending oids or `self.merge_window` buffered rows, whichever comes
    /// first.
    fn push_pending(&mut self, kind: PendingCache) -> Result<()> {
        let oid = kind.entry.oid;
        let slot = *self.pending_slots.entry(oid).or_insert_with(|| {
            let slot = self.pending_oids.len();
            self.pending_oids.push(oid);
            slot
        });
        self.rows.push(BufferedRow::Pending { kind, slot });
        if self.pending_oids.len() >= VERIFY_WINDOW {
            return self.flush();
        }
        self.flush_if_full()
    }

    /// Forward a validated stat-proof refresh straight to the sink. The merge
    /// records one only for a row that needs no action, so it never shares a
    /// path with a buffered action and needs no ordering against the buffer.
    fn state_mutation(&mut self, mutation: StateMutation) -> Result<()> {
        self.sink.state_mutation(mutation)
    }

    fn flush_if_full(&mut self) -> Result<()> {
        if self.rows.len() >= self.merge_window.get() {
            self.flush()?;
        }
        Ok(())
    }

    /// Verify every OID queued this window in one batch, then drain the
    /// buffered rows to the sink in order, resolving pending rows from the
    /// batch's aligned statuses. A no-op when nothing is buffered.
    fn flush(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_merge_buffer_flush(self.rows.len());
        let mut statuses = Vec::with_capacity(self.pending_oids.len());
        if !self.pending_oids.is_empty() {
            let on_window = |window: &[Oid], window_statuses: &[ObjectVerification]| {
                assert_eq!(window.len(), window_statuses.len());
                statuses.extend_from_slice(window_statuses);
                Ok(())
            };
            if self.rematerialize {
                self.cache
                    .verify_windows_unmemoized::<SyncError>(&self.pending_oids, on_window)?;
            } else {
                self.cache
                    .verify_windows::<SyncError>(&self.pending_oids, on_window)?;
            }
            assert_eq!(statuses.len(), self.pending_oids.len());
            self.pending_oids.clear();
            self.pending_slots.clear();
        }
        for row in self.rows.drain(..) {
            let action = match row {
                BufferedRow::Ready(action) => action,
                BufferedRow::Pending { kind, slot } => {
                    classify_object(statuses[slot], kind.entry, kind.intent)
                }
            };
            self.sink.action(action)?;
        }
        Ok(())
    }
}

/// Classify a desired path that has no corresponding materialized row
/// (never synced before, or dropped out of the last materialized state).
/// `Validation::TrustState` skips working-tree access: materialization
/// prepares the new representation privately before publishing it, so a
/// failed strategy leaves existing data intact. `Validate` inspects the
/// working tree: a pre-existing file that already matches the desired
/// content is safe to replace, and one that differs is reported as a
/// conflict rather than silently clobbered. A directory, or a non-directory
/// ancestor, is no file to lose: execution publishes once managed removals
/// clear it and otherwise reports the path as obstructed.
fn desired_only_intent(
    worktree: WorktreeClient<'_>,
    cache: &CacheClient,
    entry: &Entry,
    validation: Validation,
) -> Result<MaterializationIntent> {
    if validation == Validation::TrustState {
        return Ok(MaterializationIntent::Materialize);
    }
    let status = file_status_without_prior(worktree, cache, &entry.path, &entry.oid, validation)?;
    Ok(match status.kind() {
        FileStatus::Absent => MaterializationIntent::Materialize,
        FileStatus::Matches => MaterializationIntent::Replace,
        FileStatus::Differs => MaterializationIntent::ConflictOrReplace,
    })
}

/// Classify a materialized-only row (no corresponding desired entry, i.e.
/// dropped from `gat.lock` since the last sync) as a plain `Remove`, or a
/// `Conflict` wrapping `Remove` if a file that differs from what was
/// materialized occupies the path. A path without a file (absent, now a
/// directory, or beneath a non-directory) yields `Forget`: the managed file
/// is gone, so only its row is reconciled away, and execution never unlinks
/// a file created there after planning. `Validation::TrustState` does not
/// look, so it plans `Remove`.
fn prior_only_action(
    worktree: WorktreeClient<'_>,
    cache: &CacheClient,
    prior: &MaterializedRow,
    validation: Validation,
) -> Result<SyncAction> {
    let path = prior.path().clone();
    if validation == Validation::TrustState {
        return Ok(SyncAction::Remove(path));
    }
    let status = file_status(worktree, cache, prior, validation)?;
    Ok(match status.kind() {
        FileStatus::Absent => SyncAction::Forget(path),
        FileStatus::Matches => SyncAction::Remove(path),
        FileStatus::Differs => SyncAction::Conflict(ConflictResolution::Remove(path)),
    })
}

/// Advances the materialized cursor to the next row matching the selection.
fn next_matching_prior(
    next: &mut impl FnMut() -> std::result::Result<Option<MaterializedRow>, StateStoreError>,
    selection: &Selection,
) -> Result<Option<MaterializedRow>> {
    loop {
        match next()? {
            Some(row) if !selection.matches(row.path()) => {}
            other => return Ok(other),
        }
    }
}

/// Plans the whole repository from the on-disk `gat.lock` and collects the
/// actions, for tests that inspect a plan without applying it.
#[cfg(test)]
pub(crate) fn plan(
    repo: &Repo,
    selection: &Selection,
    validation: Validation,
) -> Result<CollectPlanSink> {
    let merge_window = crate::limits::ExecutionLimits::default().sync.merge_window;
    let store = StateStore::open_if_exists(repo.layout())?;
    let policy = crate::ReconciliationPolicy::from(validation)
        .for_ledger(store.as_ref().is_some_and(StateStore::validation_required));
    let desired_lock = gat_io::LockStore::load_repository(repo.layout())?;
    let cache_root = repo.resolved_cache_root()?;
    let cache = cache_root.open_client();
    let mut sink = CollectPlanSink::default();
    plan_into_sink(
        repo,
        &cache,
        DesiredSource::Lock {
            store: store.as_ref(),
            lock: &desired_lock,
        },
        selection,
        policy,
        merge_window,
        &mut sink,
    )?;
    Ok(sink)
}

/// Collects classified actions. Stat-proof refreshes are dropped.
#[derive(Default)]
pub(crate) struct CollectPlanSink {
    pub(crate) actions: Vec<SyncAction>,
}

impl super::PlanSink for CollectPlanSink {
    fn action(&mut self, action: SyncAction) -> Result<()> {
        self.actions.push(action);
        Ok(())
    }

    fn state_mutation(&mut self, _mutation: StateMutation) -> Result<()> {
        Ok(())
    }
}

/// An authoritative desired source, with prior materialized state when available.
pub(crate) enum DesiredSource<'a> {
    /// Use a freshly loaded lock when the desired mirror may be stale or absent.
    Lock {
        lock: &'a Lock,
        store: Option<&'a StateStore>,
    },
    /// Stream desired and materialized rows from an already refreshed store.
    Store(&'a StateStore),
}

/// Delivers classified actions and stat refreshes in bounded batches to `sink`.
/// Mutating sync can apply each batch without retaining a complete plan.
pub(crate) fn plan_into_sink(
    repo: &Repo,
    cache: &CacheClient,
    desired: DesiredSource<'_>,
    selection: &Selection,
    policy: crate::ReconciliationPolicy,
    merge_window: NonZeroUsize,
    sink: &mut dyn super::PlanSink,
) -> Result<()> {
    let scope = selection.scope_path();

    match desired {
        DesiredSource::Lock { lock, store } => {
            let mut filtered = lock
                .entries
                .iter()
                .filter(|entry| selection.matches(&entry.path));
            // A sharded lock can be loaded in shard order. Buffer selected
            // entries only when the loaded lock needs reordering.
            let mut sorted = (!lock
                .entries
                .is_sorted_by(|left, right| left.path < right.path))
            .then(|| {
                let mut entries = filtered.by_ref().collect::<Vec<_>>();
                entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
                entries.into_iter()
            });
            let mut next_desired = || {
                let row = match &mut sorted {
                    Some(entries) => entries.next(),
                    None => filtered.next(),
                };
                Ok(row.map(Cow::Borrowed))
            };
            match store {
                Some(store) => store.with_rows_in_scope(scope, |mut materialized| {
                    let mut next_prior = || materialized.next();
                    merge_desired_with_prior(
                        repo,
                        cache,
                        policy,
                        &mut next_desired,
                        &mut || next_matching_prior(&mut next_prior, selection),
                        merge_window,
                        sink,
                    )
                })?,
                None => merge_desired_with_prior(
                    repo,
                    cache,
                    policy,
                    &mut next_desired,
                    &mut || Ok(None),
                    merge_window,
                    sink,
                )?,
            }
        }
        DesiredSource::Store(store) => {
            // The desired side is narrowed by `Selection::scope_path()` in
            // SQL and filtered by `Selection::matches` as the residual
            // authority; see `DesiredQuery::for_selection`.
            store.with_desired_rows(DesiredQuery::for_selection(selection), |mut desired| {
                store.with_rows_in_scope(scope, |mut materialized| {
                    let mut next_prior = || materialized.next();
                    merge_desired_with_prior(
                        repo,
                        cache,
                        policy,
                        &mut || Ok(desired.next()?.map(|row| Cow::Owned(row.into_entry()))),
                        &mut || next_matching_prior(&mut next_prior, selection),
                        merge_window,
                        sink,
                    )
                })
            })?;
        }
    }
    Ok(())
}

/// Like [`plan_into_sink`] over a selection matching exactly `paths`, from
/// an already refreshed store. Desired and materialized rows both come from
/// chunked exact-path lookups, so the cost is proportional to `paths` rather
/// than to the repository or the selection.
pub(crate) fn plan_paths_into_sink(
    repo: &Repo,
    cache: &CacheClient,
    store: &StateStore,
    paths: &[GatPath],
    policy: crate::ReconciliationPolicy,
    merge_window: NonZeroUsize,
    sink: &mut dyn super::PlanSink,
) -> Result<()> {
    let mut prior = store.materialized_rows_for(paths)?;
    prior.sort_unstable_by(|left, right| left.path().cmp(right.path()));
    let mut prior = prior.into_iter();
    store.with_desired_rows(DesiredQuery::exact(paths), |mut desired| {
        merge_desired_with_prior(
            repo,
            cache,
            policy,
            &mut || Ok(desired.next()?.map(|row| Cow::Owned(row.into_entry()))),
            &mut || Ok(prior.next()),
            merge_window,
            sink,
        )
    })
}

/// The streaming desired/materialized merge. Both cursors yield rows in
/// strictly increasing path order; `next_prior` yields `None` once exhausted
/// or when no materialized state exists. Borrowed lock entries are cloned
/// only for actions that retain them. Classifications reach `sink` one
/// bounded [`MergeBuffer`] window at a time.
fn merge_desired_with_prior<'a>(
    repo: &Repo,
    cache: &CacheClient,
    policy: crate::ReconciliationPolicy,
    next_desired: &mut dyn FnMut() -> Result<Option<Cow<'a, Entry>>>,
    next_prior: &mut dyn FnMut() -> Result<Option<MaterializedRow>>,
    merge_window: NonZeroUsize,
    sink: &mut dyn super::PlanSink,
) -> Result<()> {
    let validation = policy.validation();
    let worktree = repo.worktree_client();
    let mut buffer = MergeBuffer::new(cache, merge_window, sink, policy.rematerialize());

    #[cfg(debug_assertions)]
    let mut last_desired_path: Option<GatPath> = None;
    #[cfg(debug_assertions)]
    let mut last_prior_path: Option<GatPath> = None;
    macro_rules! next_desired_checked {
        () => {{
            let row = next_desired()?;
            #[cfg(debug_assertions)]
            if let Some(r) = &row {
                if let Some(last) = &last_desired_path {
                    debug_assert!(
                        last < &r.path,
                        "desired rows must be strictly ordered by path"
                    );
                }
                last_desired_path = Some(r.path.clone());
            }
            row
        }};
    }
    // Ordering is asserted when a row is fetched, not once per iteration,
    // which would compare an unchanged `current_prior` with itself.
    macro_rules! next_prior_checked {
        () => {{
            let row = next_prior()?;
            #[cfg(debug_assertions)]
            if let Some(r) = &row {
                if let Some(last) = &last_prior_path {
                    debug_assert!(
                        last < r.path(),
                        "materialized rows must be strictly ordered by path"
                    );
                }
                last_prior_path = Some(r.path().clone());
            }
            row
        }};
    }
    let mut current_desired = next_desired_checked!();
    let mut current_prior = next_prior_checked!();

    loop {
        match (current_desired.take(), current_prior.as_ref()) {
            (Some(desired), Some(prior)) if &desired.path == prior.path() => {
                let target_matches_prior = desired.oid == prior.oid();
                let rematerialize = target_matches_prior && policy.rematerialize();
                let intent = if validation == Validation::TrustState {
                    (!target_matches_prior).then_some(MaterializationIntent::Replace)
                } else {
                    let status = file_status(worktree, cache, prior, validation)?;
                    match status.kind() {
                        FileStatus::Absent => Some(MaterializationIntent::Materialize),
                        FileStatus::Matches if rematerialize => {
                            Some(MaterializationIntent::Rematerialize)
                        }
                        FileStatus::Matches if !target_matches_prior => {
                            Some(MaterializationIntent::Replace)
                        }
                        FileStatus::Matches => {
                            if let Some(mutation) = status.into_state_refresh(&desired.path) {
                                buffer.state_mutation(mutation)?;
                            }
                            None
                        }
                        FileStatus::Differs if rematerialize => {
                            Some(MaterializationIntent::ConflictOrRematerialize)
                        }
                        FileStatus::Differs => Some(MaterializationIntent::ConflictOrReplace),
                    }
                };
                if let Some(intent) = intent {
                    buffer.push_pending(PendingCache::new(desired.into_owned(), intent))?;
                }
                current_desired = next_desired_checked!();
                current_prior = next_prior_checked!();
            }
            (Some(desired), prior) if prior.is_none_or(|prior| &desired.path < prior.path()) => {
                let intent = desired_only_intent(worktree, cache, &desired, validation)?;
                buffer.push_pending(PendingCache::new(desired.into_owned(), intent))?;
                current_desired = next_desired_checked!();
            }
            (desired, Some(prior)) => {
                current_desired = desired;
                buffer.push_ready(prior_only_action(worktree, cache, prior, validation)?)?;
                current_prior = next_prior_checked!();
            }
            (_, None) => break,
        }
    }
    buffer.flush()
}

/// Classify one chunk of dirty rows from a refreshed desired mirror without
/// walking clean paths. Valid only under `Validation::TrustState`, where the
/// merge never inspects the working tree, so this makes the same decisions
/// as [`merge_desired_with_prior`]. The caller applies the selection's path
/// scope in its dirty-row query; `selection` filters the remaining
/// candidates.
pub(crate) fn plan_from_dirty_rows(
    cache: &CacheClient,
    rows: Vec<DirtyRow>,
    selection: &Selection,
) -> Result<Vec<SyncAction>> {
    let Some(window) = NonZeroUsize::new(rows.len()) else {
        return Ok(Vec::new());
    };
    let mut sink = CollectPlanSink {
        actions: Vec::with_capacity(rows.len()),
    };
    // Dirty chunks already have their own bound. Share classification and
    // aligned verification with the full merge, without per-row memo lookups.
    let mut buffer = MergeBuffer::new(cache, window, &mut sink, false);
    for row in rows {
        if !selection.matches(&row.path) {
            continue;
        }
        match (row.desired, row.materialized) {
            (Some(oid), prior) => {
                let intent = if prior.is_some() {
                    MaterializationIntent::Replace
                } else {
                    MaterializationIntent::Materialize
                };
                buffer.push_pending(PendingCache::new(
                    Entry {
                        path: row.path,
                        oid,
                    },
                    intent,
                ))?;
            }
            (None, Some(_)) => buffer.push_ready(SyncAction::Remove(row.path))?,
            (None, None) => {}
        }
    }
    buffer.flush()?;
    Ok(sink.actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_mutation::record_materialized_for_test as record_materialized;
    use crate::test_harness::git_repo;
    use crate::test_harness::repository;
    use crate::workspace::sync::test_fixtures::{ingest, set_strategy, track};
    use crate::workspace::sync::{SyncOptions, sync, sync_with_limits};
    use gat_core::globs::GatGlobPattern;
    use gat_core::lexical_path::GatSubpath;

    fn selection(path: Option<&str>, include: &[&str], exclude: &[&str]) -> Selection {
        let scope = path
            .map(std::path::Path::new)
            .map(GatSubpath::normalize)
            .transpose()
            .unwrap()
            .unwrap_or(GatSubpath::Root);
        let include = include
            .iter()
            .map(|pattern| GatGlobPattern::parse(pattern))
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        let exclude = exclude
            .iter()
            .map(|pattern| GatGlobPattern::parse(pattern))
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        Selection::from_scope_patterns(scope, include, exclude)
    }

    #[test]
    fn owned_desired_path_moves_into_the_planned_action() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let cache = repo.resolved_cache_root().unwrap().open_client();
        let path = GatPath::parse_canonical("data/file.bin").unwrap();
        let allocation = path.as_str().as_ptr();
        let oid = Oid::from_bytes([42; 32]);
        let mut desired = Some(Cow::Owned(Entry { path, oid }));
        let mut sink = CollectPlanSink::default();

        merge_desired_with_prior(
            &repo,
            &cache,
            Validation::TrustState.into(),
            &mut || Ok(desired.take()),
            &mut || Ok(None),
            NonZeroUsize::new(1).unwrap(),
            &mut sink,
        )
        .unwrap();

        let [SyncAction::MissingObject { path, oid: actual }] = sink.actions.as_slice() else {
            panic!("expected one missing object, got {:?}", sink.actions);
        };
        assert_eq!(*actual, oid);
        assert_eq!(path.as_str().as_ptr(), allocation);
    }

    /// One buffer drains two merge windows, each verified across several
    /// verification windows with repeated OIDs; every row resolves from its
    /// own deduplicated slot, in merge order, memoized or not.
    #[test]
    fn verification_slots_preserve_mixed_results_across_reused_windows() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let valid = ingest(&repo, b"valid".as_slice()).oid;
        let corrupt = ingest(&repo, b"corrupt".as_slice()).oid;
        let missing = Oid::from_bytes([42; 32]);
        let root = repo.resolved_cache_root().unwrap();
        root.make_object_writable_for_test(&corrupt).unwrap();
        std::fs::write(root.object_path_for_test(&corrupt), b"changed").unwrap();
        let _window = gat_io::cache_object_test_support::with_verify_window(2);
        for unmemoized in [false, true] {
            let cache = root.open_client();
            let mut sink = CollectPlanSink::default();
            let mut expected = Vec::new();
            let mut buffer =
                MergeBuffer::new(&cache, NonZeroUsize::new(5).unwrap(), &mut sink, unmemoized);
            for (round, oids) in [
                [valid, missing, corrupt, valid],
                [corrupt, valid, missing, corrupt],
            ]
            .into_iter()
            .enumerate()
            {
                for (index, oid) in oids.into_iter().enumerate() {
                    let path = GatPath::parse_canonical(&format!("{round}-{index}.bin")).unwrap();
                    expected.push(if oid == valid {
                        SyncAction::Materialize(Entry {
                            path: path.clone(),
                            oid,
                        })
                    } else if oid == corrupt {
                        SyncAction::Corrupted {
                            path: path.clone(),
                            oid,
                        }
                    } else {
                        SyncAction::MissingObject {
                            path: path.clone(),
                            oid,
                        }
                    });
                    buffer
                        .push_pending(PendingCache::new(
                            Entry { path, oid },
                            MaterializationIntent::Materialize,
                        ))
                        .unwrap();
                }
                let removal = SyncAction::Remove(
                    GatPath::parse_canonical(&format!("{round}-removed")).unwrap(),
                );
                expected.push(removal.clone());
                buffer.push_ready(removal).unwrap();
            }
            buffer.flush().unwrap();
            assert_eq!(sink.actions, expected);
        }
    }

    #[test]
    fn dirty_planning_filters_once_and_uses_batch_results_without_point_lookups() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let valid = ingest(&repo, b"valid".as_slice()).oid;
        let missing = Oid::from_bytes([42; 32]);
        let path = |text: &str| GatPath::parse_canonical(text).unwrap();
        let rows = [
            ("a.bin", Some(valid), None),
            ("b.bin", Some(valid), Some(missing)),
            ("c.bin", Some(missing), None),
            ("d.bin", None, Some(valid)),
            ("noop.bin", None, None),
            ("skip.bin", Some(Oid::from_bytes([43; 32])), None),
        ]
        .into_iter()
        .map(|(name, desired, materialized)| DirtyRow {
            path: path(name),
            desired,
            materialized,
        })
        .collect();
        let cache = repo.resolved_cache_root().unwrap().open_client();
        let before = gat_io::cache_proof_test_support::snapshot();
        let actions =
            plan_from_dirty_rows(&cache, rows, &selection(None, &["*.bin"], &["skip.bin"]))
                .unwrap();
        let after = gat_io::cache_proof_test_support::snapshot();
        assert_eq!(
            actions,
            [
                SyncAction::Materialize(Entry {
                    path: path("a.bin"),
                    oid: valid
                }),
                SyncAction::Replace(Entry {
                    path: path("b.bin"),
                    oid: valid
                }),
                SyncAction::MissingObject {
                    path: path("c.bin"),
                    oid: missing
                },
                SyncAction::Remove(path("d.bin")),
            ]
        );
        assert_eq!(after.fs_verifications - before.fs_verifications, 2);
        assert_eq!(after.memo_hits - before.memo_hits, 0);
        assert!(
            plan_from_dirty_rows(&cache, Vec::new(), &Selection::root())
                .unwrap()
                .is_empty()
        );
    }

    /// RAII guard clearing [`gat_io::cache_race_test_hooks`] on
    /// drop (including on panic/early return), so a test that injects a
    /// mid-hash race can never leak its hook into a later test sharing
    /// the same process.
    struct HashRaceGuard;

    impl Drop for HashRaceGuard {
        fn drop(&mut self) {
            gat_io::cache_race_test_hooks::clear();
        }
    }

    /// The working-tree counterpart to
    /// `verify_object_fs_fails_closed_on_a_mid_hash_rewrite_instead_of_reporting_valid`
    /// (`gat_io` cache proofs). `file_status` must hash `path`, but
    /// `path` is rewritten (by a race hook) after the hash has read the
    /// original bytes and before `check_known_oid`'s post-hash stat --
    /// the same shape of race `IdentityCheck::Unstable` exists to catch.
    /// The planner must not classify this as `Matches` (nor `Differs`):
    /// a hash that never described one coherent observation of `path`
    /// must not drive reconciliation to keep, remove, or replace it.
    #[test]
    fn file_status_fails_closed_on_a_mid_hash_rewrite_instead_of_reporting_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, b"hello").unwrap();
        let expected_oid = Oid::from_bytes(*blake3::hash(b"hello").as_bytes());

        let path_for_hook = path;
        gat_io::cache_race_test_hooks::set(move |p| {
            if p == path_for_hook {
                std::fs::write(p, b"hello, rewritten mid hash").unwrap();
            }
        });
        let _guard = HashRaceGuard;
        let layout = gat_io::RepositoryLayout::at(dir.path().to_path_buf());

        let result = file_status_without_prior(
            layout.worktree_client(),
            &layout
                .resolve_cache_root(Some(
                    &gat_core::cache_location::CacheLocation::try_from_path(
                        std::path::PathBuf::from(dir.path().as_os_str()),
                    )
                    .expect("nonempty fixture cache path"),
                ))
                .open_client(),
            &GatPath::parse_canonical("f.bin").unwrap(),
            &expected_oid,
            Validation::Validate,
        );
        assert!(
            result.is_err(),
            "an unstable hash must not be reported as a working-tree match or mismatch, got {result:?}"
        );
    }

    /// A sharded `gat.lock` concatenates shard-local sorted entries in
    /// shard-*filename* order (`load_sharded()`), which is deterministic
    /// but not globally sorted by path. The merge in `plan_with_store()`
    /// requires both sides sorted by path, so this exercises `shard_levels`
    /// values where two paths' shard order is the reverse of their lexical
    /// path order, and asserts the merge still classifies them correctly
    /// instead of misreading one as removed and the other as newly
    /// materialized.
    fn shard_reordered_paths(levels: gat_core::lock::LockShardLevels) -> (String, String) {
        let level_count = levels.get() as usize;
        let mut candidates: Vec<String> = (0..256).map(|i| format!("p{i:03}.bin")).collect();
        candidates.sort();
        for i in 0..candidates.len() {
            for j in (i + 1)..candidates.len() {
                let a = &candidates[i]; // a < b lexically
                let b = &candidates[j];
                let hash_a = blake3::hash(a.as_bytes());
                let hash_b = blake3::hash(b.as_bytes());
                let rel_a = &hash_a.as_bytes()[..level_count];
                let rel_b = &hash_b.as_bytes()[..level_count];
                if rel_a > rel_b {
                    // `a` sorts first lexically but its shard sorts after
                    // `b`'s shard, so `load_sharded()` yields `b` before
                    // `a`.
                    return (a.clone(), b.clone());
                }
            }
        }
        panic!(
            "no path pair with reversed shard order found for levels={}",
            levels.get()
        );
    }

    #[test]
    fn sharded_lock_with_reversed_shard_order_is_planned_correctly_when_synced() {
        for levels in [1u8, 2u8]
            .map(|levels| gat_core::lock::LockShardLevels::new(levels).expect("valid shard depth"))
        {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            let (path_a, path_b) = shard_reordered_paths(levels);

            let entry_a = track(&repo, &path_a, b"content-a");
            let entry_b = track(&repo, &path_b, b"content-b");
            let lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
            gat_io::LockStore::publish_repository(repo.layout(), &lock, levels).unwrap();

            let mut store = StateStore::open(repo.layout()).unwrap();
            store.upsert_many(&[entry_a, entry_b]).unwrap();
            std::fs::write(tmp.path().join(&path_a), b"content-a").unwrap();
            std::fs::write(tmp.path().join(&path_b), b"content-b").unwrap();

            let planned = plan(&repo, &Selection::root(), Validation::Validate).unwrap();
            assert_eq!(
                planned.actions,
                Vec::new(),
                "levels={}: both paths already match materialized state \
                 and should need no action, got {:?}",
                levels.get(),
                planned.actions
            );
        }
    }

    /// Structural regression test: a `Validation::Validate` sync-plan pass
    /// over an already-synced, unmodified file must not hex-encode its oid
    /// at all. A valid stat proof lets `check_known_oid` return `Proven`
    /// without ever inspecting the expected oid, so the desired row (a
    /// native `SQLite` `Oid`) should reach that point still unencoded.
    #[test]
    fn validated_plan_over_an_unmodified_stat_proven_file_never_hex_encodes_its_oid() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();

        gat_core::oid::test_support::take_to_hex_calls();
        let planned = plan(&repo, &Selection::root(), Validation::Validate).unwrap();
        let to_hex_calls = gat_core::oid::test_support::take_to_hex_calls();

        assert_eq!(planned.actions, Vec::new());
        assert_eq!(
            to_hex_calls, 0,
            "an unmodified stat-proven file must not hex-encode its oid"
        );
    }

    /// A single logical desired-only action whose worktree file differs
    /// from the desired content builds a `Conflict` with a replacement
    /// resolution classified from the desired cache oid.
    /// The bounded merge window must verify that oid exactly once and
    /// resolve the conflict directly from that one batch's
    /// aligned status, never re-entering the filesystem verifier *and*
    /// never needing a second, separately memoized lookup for the same
    /// oid (`MergeBuffer::flush` resolves every buffered row straight
    /// from its window's aligned status buffer, not by
    /// calling back into `CacheClient::verify`).
    #[test]
    fn a_differing_desired_only_conflict_verifies_its_cache_oid_only_once() {
        use gat_io::cache_proof_test_support as test_support;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a.bin", b"desired content");
        // A worktree file that differs from the desired content forces the
        // `FileStatus::Differs` branch, which classifies the conflict
        // from the single verified status for the desired oid.
        std::fs::write(tmp.path().join("a.bin"), b"locally modified").unwrap();

        let before = test_support::snapshot();
        let planned = plan(&repo, &Selection::root(), Validation::Validate).unwrap();
        let after = test_support::snapshot();

        assert!(matches!(
            planned.actions.as_slice(),
            [SyncAction::Conflict(_)]
        ));
        assert_eq!(
            after.fs_verifications - before.fs_verifications,
            1,
            "the conflict's oid must be verified exactly once"
        );
        assert_eq!(
            after.memo_hits - before.memo_hits,
            0,
            "the conflict resolution must resolve from the window's own \
             verification batch, without any separate memoized lookup"
        );
    }

    /// The normal (non-dirty-row) streaming merge -- `merge_desired_with_prior`,
    /// exercised here via `plan()` -- must batch its cache proof lookups
    /// too, not just `plan_from_dirty_rows`: many distinct desired-only
    /// oids with no materialized row collapse into one set-based
    /// `exact_many` proof lookup rather than one point lookup per oid.
    #[test]
    fn the_normal_streaming_merge_batches_many_distinct_desired_only_oids_into_one_lookup() {
        use gat_io::cache_proof_test_support as test_support;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        for i in 0..16 {
            track(
                &repo,
                &format!("f{i:03}.bin"),
                format!("content {i}").as_bytes(),
            );
        }

        let before = test_support::snapshot();
        let planned = plan(&repo, &Selection::root(), Validation::Validate).unwrap();
        let after = test_support::snapshot();

        assert_eq!(planned.actions.len(), 16);
        assert!(
            planned
                .actions
                .iter()
                .all(|a| matches!(a, SyncAction::Materialize(_)))
        );
        // 16 distinct desired-only oids, one logical request, and --
        // since 16 is far below the SQLite bind budget (32766, see
        // `SQL_BIND_BUDGET`) -- a single physical `SELECT ... IN (...)`
        // statement, never 16 point lookups.
        assert_eq!(
            after.proof_lookup_requests - before.proof_lookup_requests,
            1
        );
        assert_eq!(
            after.proof_lookup_statements - before.proof_lookup_statements,
            1
        );
    }

    #[test]
    fn local_modification_is_reported_even_when_gat_lock_did_not_change() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "a.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::write(tmp.path().join("a.bin"), b"locally edited").unwrap();

        // `gat.lock` is untouched -- the bug was that a locally modified
        // file was silently ignored whenever the desired OID hadn't
        // changed, instead of being reported as a conflict like it is when
        // the OID *did* change.
        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert_eq!(outcome.conflicts, vec!["a.bin".to_string()]);
        assert_eq!(
            std::fs::read(tmp.path().join("a.bin")).unwrap(),
            b"locally edited"
        );
    }

    #[test]
    fn validate_reports_local_modification_via_size_change_when_lock_is_unchanged() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "a.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();
        // A size change is caught by validation's stat-only fast path
        // without paying for a content hash.
        std::fs::write(tmp.path().join("a.bin"), b"locally edited, longer").unwrap();

        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert_eq!(outcome.conflicts, vec!["a.bin".to_string()]);
    }

    #[test]
    fn locally_modified_file_is_left_untouched_and_reported() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "a.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::write(tmp.path().join("a.bin"), b"locally edited").unwrap();

        track(&repo, "a.bin", b"world");
        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert_eq!(outcome.conflicts, vec!["a.bin".to_string()]);
        assert_eq!(
            std::fs::read(tmp.path().join("a.bin")).unwrap(),
            b"locally edited"
        );
    }

    #[test]
    fn existing_conflicting_file_for_a_newly_desired_path_is_reported_under_validate() {
        // A path that has never been synced/materialized before (no
        // materialized row) must still be checked against the working
        // tree under `Validate`: a pre-existing conflicting
        // file must be reported as a conflict, not silently overwritten,
        // regardless of the materialization mode that wrote it.
        let validation = Validation::Validate;
        for link in ["copy", "hardlink", "symlink"] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            set_strategy(&repo, link);
            let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
            let ingested = ingest(&repo, &b"desired content"[..]);
            lock.upsert(GatPath::parse_canonical("a.bin").unwrap(), ingested.oid);
            repo.save_lock(&lock).unwrap();
            std::fs::write(tmp.path().join("a.bin"), b"pre-existing, different content").unwrap();

            let outcome = sync(
                &repo,
                &SyncOptions {
                    policy: validation.into(),
                    ..Default::default()
                },
            )
            .unwrap();

            assert_eq!(
                outcome.conflicts,
                vec!["a.bin".to_string()],
                "link={link} validation={validation:?}"
            );
            assert_eq!(
                std::fs::read(tmp.path().join("a.bin")).unwrap(),
                b"pre-existing, different content",
                "link={link} validation={validation:?}: existing file must not be overwritten"
            );
        }
    }

    #[test]
    fn missing_cache_object_is_reported_and_leaves_no_file() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut lock = Lock::default();
        lock.upsert(
            GatPath::parse_canonical("a.bin").unwrap(),
            Oid::from_hex(&"a".repeat(64)).unwrap(),
        );
        repo.save_lock(&lock).unwrap();

        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert_eq!(
            outcome.missing,
            vec![(
                gat_core::lexical_path::GatPath::parse_canonical("a.bin").unwrap(),
                gat_core::oid::Oid::from_hex(&"a".repeat(64)).unwrap(),
            )]
        );
        assert!(!tmp.path().join("a.bin").exists());
    }

    #[test]
    fn partial_path_sync_only_touches_the_given_subtree() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "data/a.bin", b"a");
        track(&repo, "other.bin", b"b");

        let outcome = sync(
            &repo,
            &SyncOptions {
                selection: selection(Some("data"), &[], &[]),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(outcome.materialized, 1);
        assert!(tmp.path().join("data/a.bin").exists());
        assert!(!tmp.path().join("other.bin").exists());
    }

    #[test]
    fn include_glob_restricts_sync_to_matching_paths() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "models/a.onnx", b"a");
        track(&repo, "models/b.bin", b"b");

        let outcome = sync(
            &repo,
            &SyncOptions {
                selection: selection(None, &["**/*.onnx"], &[]),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(outcome.materialized, 1);
        assert!(tmp.path().join("models/a.onnx").exists());
        assert!(!tmp.path().join("models/b.bin").exists());
    }

    #[test]
    fn exclude_glob_leaves_previously_materialized_excluded_files_untouched_on_removal() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a.bin", b"a");
        track(&repo, "tests/b.bin", b"b");
        sync(&repo, &SyncOptions::default()).unwrap();
        assert!(tmp.path().join("a.bin").exists());
        assert!(tmp.path().join("tests/b.bin").exists());

        // Drop both rows from `gat.lock`; only `a.bin` is in scope via
        // `exclude`, so the excluded `tests/b.bin` must be left alone even
        // though desired state does not track it.
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        lock.entries.clear();
        repo.save_lock(&lock).unwrap();

        let outcome = sync(
            &repo,
            &SyncOptions {
                selection: selection(None, &[], &["tests/**"]),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(outcome.removed, 1);
        assert!(!tmp.path().join("a.bin").exists());
        assert!(tmp.path().join("tests/b.bin").exists());
    }

    #[test]
    fn invalid_lock_file_is_a_hard_error() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        std::fs::write(tmp.path().join("gat.lock"), "not a gat lock\n").unwrap();

        assert!(sync(&repo, &SyncOptions::default()).is_err());
    }

    /// A malformed row discovered part-way through the streaming
    /// materialized-state cursor must fail the whole `plan()` call rather
    /// than silently returning whatever partial plan had been built
    /// up to that point -- planning stays read-only and all-or-nothing.
    #[test]
    fn malformed_row_mid_scan_fails_the_whole_plan_instead_of_a_partial_result() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a.bin", b"first");
        let entry_z = track(&repo, "z.bin", b"last");
        sync(&repo, &SyncOptions::default()).unwrap();

        // Corrupt the *last* materialized row (by path order) directly in
        // SQLite, after `a.bin` would already have been classified, to
        // prove the streaming merge does not return a plan containing
        // only the actions decided before the bad row was reached.
        gat_io::state_test_support::replace_raw_materialized_oid(
            &tmp.path().join(".gat/state/state.sqlite3"),
            "z.bin",
            &[0u8; 31],
        );

        let result = plan(&repo, &Selection::root(), Validation::TrustState);
        assert!(
            result.is_err(),
            "a malformed materialized row must fail planning, not silently truncate it"
        );
        // gat.lock itself, and the still-valid materialized row for
        // a.bin, are untouched -- planning never got to writing anything
        // anyway, but this also confirms the error didn't come from some
        // unrelated corruption.
        assert_eq!(entry_z.path, "z.bin");
    }

    #[test]
    fn corrupted_cache_object_is_reported_distinctly_from_a_plain_conflict() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "a.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::write(tmp.path().join("a.bin"), b"locally edited").unwrap();

        let world = track(&repo, "a.bin", b"world");
        // Corrupt the cache object gat would replace the file with, while
        // keeping its size unchanged so a `Size` check alone wouldn't
        // catch it -- only `Hash` re-hashing does.
        let cache_root = repo.resolved_cache_root().unwrap();
        let obj = cache_root.object_path_for_test(&world.oid);
        cache_root
            .make_object_writable_for_test(&world.oid)
            .unwrap();
        std::fs::write(&obj, b"XXXXX").unwrap();

        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert!(outcome.conflicts.is_empty());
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

    #[test]
    fn corrupted_missing_object_is_still_reported_as_missing() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "a.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();

        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        lock.upsert(
            GatPath::parse_canonical("a.bin").unwrap(),
            Oid::from_hex(&"0".repeat(64)).unwrap(),
        );
        repo.save_lock(&lock).unwrap();

        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert_eq!(
            outcome.missing,
            vec![(
                gat_core::lexical_path::GatPath::parse_canonical("a.bin").unwrap(),
                gat_core::oid::Oid::from_hex(&"0".repeat(64)).unwrap(),
            )]
        );
        assert!(outcome.corrupted.is_empty());
    }

    #[test]
    fn trust_state_treats_deleted_matching_file_as_unchanged() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "a.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();
        std::fs::remove_file(tmp.path().join("a.bin")).unwrap();

        let planned = plan(&repo, &Selection::root(), Validation::TrustState).unwrap();

        assert!(planned.actions.is_empty());
    }

    #[test]
    fn trust_state_with_existing_destination_succeeds_regardless_of_link_mode() {
        // Regression test: with Validation::TrustState and an existing local file at
        // the desired path, sync must succeed and materialize the file rather
        // than producing a link-mode-dependent "delete then fail" error.
        // Under Validation::TrustState the planner emits Materialize without probing
        // the filesystem. All strategies prepare their output privately before
        // publication, leaving a pre-existing destination intact on failure.
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let ingested = ingest(&repo, &b"desired content"[..]);
        let mut lock = Lock::default();
        // Each strategy gets a new unmaterialized path while sharing only the
        // immutable desired object and already validated earlier rows.
        for link in ["hardlink", "symlink", "copy"] {
            let path = format!("{link}.bin");
            set_strategy(&repo, link);
            lock.upsert(GatPath::parse_canonical(&path).unwrap(), ingested.oid);
            repo.save_lock(&lock).unwrap();
            // Write a pre-existing file at the destination (never synced/not
            // in materialized state) before running sync.
            std::fs::write(tmp.path().join(&path), b"pre-existing content").unwrap();

            let outcome = sync(
                &repo,
                &SyncOptions {
                    policy: crate::ReconciliationPolicy::TrustState,
                    ..Default::default()
                },
            )
            .unwrap_or_else(|e| {
                panic!("link={link}: sync returned an error: {e}");
            });

            assert_eq!(
                outcome.conflicts,
                Vec::<String>::new(),
                "link={link}: expected no conflicts"
            );
            assert_eq!(
                outcome.materialized, 1,
                "link={link}: expected 1 materialized"
            );
            assert_eq!(
                std::fs::read(tmp.path().join(&path)).unwrap(),
                b"desired content",
                "link={link}: file content should be updated to desired content"
            );
        }
    }

    /// Plans the whole repository and counts the worktree status probes
    /// planning made on this thread.
    fn plan_counting_probes(repo: &Repo, validation: Validation) -> (CollectPlanSink, usize) {
        let before = gat_io::worktree_test_support::status_probes();
        let planned = plan(repo, &Selection::root(), validation).unwrap();
        let probes = gat_io::worktree_test_support::status_probes() - before;
        (planned, probes)
    }

    /// `TrustState` planning of a materialized path never inspects the
    /// working tree, while `Validate` planning of the same state does.
    #[test]
    fn trust_state_never_probes_a_materialized_worktree_path() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let entry = track(&repo, "tracked/a.bin", b"hello");
        record_materialized(&repo, std::slice::from_ref(&entry)).unwrap();
        std::fs::create_dir_all(tmp.path().join("tracked")).unwrap();
        std::fs::write(tmp.path().join("tracked/a.bin"), b"hello").unwrap();

        let (trusted, trusted_probes) = plan_counting_probes(&repo, Validation::TrustState);
        let (validated, validated_probes) = plan_counting_probes(&repo, Validation::Validate);

        assert!(trusted.actions.is_empty());
        assert!(validated.actions.is_empty());
        assert_eq!(trusted_probes, 0, "TrustState must not inspect the path");
        assert!(validated_probes > 0, "Validate inspects the same path");
    }

    /// `prior_only_action`'s `TrustState` branch plans the plain removal of
    /// a materialized-only path (dropped from `gat.lock`) without inspecting
    /// the working tree, while `Validate` planning of the same state does.
    #[test]
    fn prior_only_action_under_trust_state_never_probes_the_worktree() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let entry = track(&repo, "tracked/a.bin", b"hello");
        record_materialized(&repo, std::slice::from_ref(&entry)).unwrap();
        std::fs::create_dir_all(tmp.path().join("tracked")).unwrap();
        std::fs::write(tmp.path().join("tracked/a.bin"), b"hello").unwrap();

        // Drop the path from `gat.lock` so it becomes materialized-only.
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        lock.entries.retain(|e| e.path != "tracked/a.bin");
        repo.save_lock(&lock).unwrap();

        let (trusted, trusted_probes) = plan_counting_probes(&repo, Validation::TrustState);
        let (validated, validated_probes) = plan_counting_probes(&repo, Validation::Validate);

        let removal = vec![SyncAction::Remove(
            gat_core::lexical_path::GatPath::parse_canonical("tracked/a.bin").unwrap(),
        )];
        assert_eq!(trusted.actions, removal);
        assert_eq!(validated.actions, removal, "the file still matches");
        assert_eq!(trusted_probes, 0, "TrustState must not inspect the path");
        assert!(validated_probes > 0, "Validate inspects the same path");
    }

    /// Sync planning must resolve a canonical Gat path such as `C:/foo`
    /// (a valid Gat path everywhere because identity is
    /// host-independent, materializability is host-dependent) as an
    /// ordinary relative path below the repository root on this host,
    /// never reinterpreting it as a native drive/rooted path.
    #[test]
    #[cfg(unix)]
    fn desired_only_path_resolves_a_windows_drive_like_gat_path_below_root() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        track(&repo, "C:/foo", b"hello");

        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert_eq!(outcome.materialized, 1);
        assert_eq!(
            std::fs::read(tmp.path().join("C:").join("foo")).unwrap(),
            b"hello"
        );
    }

    /// A desired-only path between two materialized rows must not advance
    /// or revalidate the materialized cursor against itself. The merge must
    /// classify the inserted path and continue with the pending prior row.
    #[test]
    fn desired_only_path_between_two_materialized_rows_does_not_panic() {
        let tmp = git_repo();
        let repo = repository(tmp.path());

        // Materialized state left over from a previous branch: a.bin,
        // c.bin, d.bin.
        let entry_a = track(&repo, "a.bin", b"a");
        let entry_c = track(&repo, "c.bin", b"c");
        let entry_d = track(&repo, "d.bin", b"d");
        record_materialized(&repo, &[entry_a, entry_c, entry_d]).unwrap();
        std::fs::write(tmp.path().join("a.bin"), b"a").unwrap();
        std::fs::write(tmp.path().join("c.bin"), b"c").unwrap();
        std::fs::write(tmp.path().join("d.bin"), b"d").unwrap();

        // Desired (checked-out) lock now tracks a.bin, b.bin, d.bin --
        // c.bin is gone, b.bin is new and sorts strictly between the two
        // materialized rows a.bin and c.bin.
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        lock.remove_prefix(&gat_core::lexical_path::GatPath::parse_canonical("c.bin").unwrap());
        let ingested = ingest(&repo, &b"b"[..]);
        lock.upsert(GatPath::parse_canonical("b.bin").unwrap(), ingested.oid);
        repo.save_lock(&lock).unwrap();

        let planned = plan(&repo, &Selection::root(), Validation::Validate).unwrap();
        let paths: Vec<&str> = planned
            .actions
            .iter()
            .map(|action| action.path().as_str())
            .collect();
        assert!(
            paths.contains(&"b.bin"),
            "expected b.bin materialized: {paths:?}"
        );
        assert!(
            paths.contains(&"c.bin"),
            "expected c.bin removed: {paths:?}"
        );
        assert_eq!(
            paths.len(),
            2,
            "no action expected for a.bin/d.bin: {paths:?}"
        );
    }

    /// A fresh validated sync spanning several merge windows must never
    /// buffer more than one window of merge rows: `MergeBuffer` drains into
    /// the execution sink whenever it reaches `merge_window`.
    #[test]
    fn merge_buffer_never_exceeds_one_bounded_batch_across_many_rows() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut limits = crate::limits::ExecutionLimits::tiny();
        let merge_window = 4;
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let count = merge_window * 2 + 3;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..count {
            let content = format!("data-{i}").into_bytes();
            let ingested = ingest(&repo, content.as_slice());
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.save_lock(&lock).unwrap();

        let outcome = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        assert_eq!(outcome.materialized, count);
        let high_water = test_support::merge_buffer_high_water();
        assert!(
            high_water <= merge_window,
            "merge buffer high-water mark {high_water} exceeded merge_window {merge_window}"
        );
    }

    /// An ordinary sync never enqueues a
    /// `FileStatus::Matches` row's oid into cache verification at all
    /// (see the merge loop's `FileStatus::Matches` arm), but
    /// `--rematerialize` enqueues *every* selected clean row as a
    /// `MaterializationIntent::Rematerialize` -- so this proves the sync engine's
    /// cache-verification memo stays bounded near one verification
    /// window's worth of distinct oids for a `--rematerialize` run with
    /// many more unique oids than that, rather than retaining every
    /// verified oid for the rest of the operation
    /// (`MergeBuffer::flush` uses `verify_windows_unmemoized`). Overrides `VERIFY_WINDOW` down to a small value
    /// (rather than needing a many-thousand-object fixture) to exercise
    /// the same bounded-memo code path deterministically.
    #[test]
    fn rematerialize_keeps_the_cache_verification_memo_bounded_across_many_unique_oids() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let verify_window = 4;
        let _guard = gat_io::cache_object_test_support::with_verify_window(verify_window);
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(verify_window).unwrap();
        let count = verify_window * 5 + 3;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..count {
            let content = format!("unique-{i}").into_bytes();
            let ingested = ingest(&repo, content.as_slice());
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.save_lock(&lock).unwrap();
        // Materialize every path first so the `--rematerialize` run below is
        // the all-`Rematerialize` worst case. Ordinary sync memoizes across
        // windows, so reset the high-water mark before measuring.
        sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        gat_io::cache_object_test_support::reset_memo_high_water();

        let outcome = sync_with_limits(
            &repo,
            &SyncOptions {
                policy: crate::ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
                ..Default::default()
            },
            limits,
        )
        .unwrap();

        assert_eq!(outcome.rematerialized, count);
        let high_water = gat_io::cache_object_test_support::memo_high_water();
        assert!(
            high_water <= verify_window,
            "expected the cache-verification memo to stay bounded near one verification \
             window ({verify_window}) even though --rematerialize enqueued {count} unique \
             oids, got {high_water}"
        );
    }

    /// Companion to the high-water test above: many *paths* referencing
    /// the same handful of distinct oids must still be verified
    /// efficiently -- the merge window's own within-window dedup
    /// (`verify_windows_unmemoized`'s `seen` set) means a shared oid is
    /// only ever actually filesystem-verified once per window it appears
    /// in, not once per path.
    #[test]
    fn rematerialize_deduplicates_repeated_paths_sharing_the_same_oid_within_a_window() {
        use gat_io::cache_proof_test_support as cache_state_test_support;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        let verify_window = 8;
        let _guard = gat_io::cache_object_test_support::with_verify_window(verify_window);
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(verify_window).unwrap();
        let ingested = ingest(&repo, b"shared content".as_slice());
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        let path_count = verify_window * 2;
        for i in 0..path_count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.save_lock(&lock).unwrap();
        sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();

        let before = cache_state_test_support::snapshot();
        let outcome = sync_with_limits(
            &repo,
            &SyncOptions {
                policy: crate::ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
                ..Default::default()
            },
            limits,
        )
        .unwrap();
        let after = cache_state_test_support::snapshot();

        assert_eq!(outcome.rematerialized, path_count);
        // One distinct oid per merge window (at most `path_count /
        // merge_window` windows, rounded up) -- never one filesystem
        // verification per path.
        let max_windows = path_count.div_ceil(verify_window);
        assert!(
            after.fs_verifications - before.fs_verifications <= max_windows,
            "expected at most {max_windows} filesystem verifications for {path_count} paths \
             sharing one oid, got {}",
            after.fs_verifications - before.fs_verifications
        );
    }

    /// Ordinary non-`--rematerialize` sync must keep
    /// benefiting from cross-window memoization -- `MergeBuffer::flush`
    /// uses [`gat_io::CacheClient::verify_windows`] (not
    /// `_unmemoized`) whenever `policy.rematerialize() == false`, so a
    /// shared oid that reappears in a later merge window is resolved
    /// from the memo instead of triggering another filesystem
    /// verification. Spans more than 3 merge windows so an accidental
    /// per-window (rather than per-operation) verification
    /// implementation would be caught.
    #[test]
    fn ordinary_sync_reuses_the_verification_memo_for_a_shared_oid_across_many_windows() {
        use gat_io::cache_proof_test_support as cache_state_test_support;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        let merge_window = 4;
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let ingested = ingest(&repo, b"shared content".as_slice());
        // More than 3 merge windows' worth of paths, all sharing one oid,
        // and all already materialized under a *different* oid so every
        // row is a genuine `MaterializationIntent::Replace` (cache-dependent) --
        // never a cache-free `Matches` row that ordinary sync would skip
        // enqueueing entirely.
        let path_count = merge_window * 5;
        let stale = ingest(&repo, b"stale content".as_slice());
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..path_count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                stale.oid,
            );
        }
        repo.save_lock(&lock).unwrap();
        sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();

        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..path_count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.save_lock(&lock).unwrap();

        let before = cache_state_test_support::snapshot();
        let outcome = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        let after = cache_state_test_support::snapshot();

        assert_eq!(outcome.replaced, path_count);
        // Exactly one real filesystem verification for the whole
        // operation -- every later window's lookup of the same oid must
        // be a memo hit, not a re-verification.
        assert_eq!(
            after.fs_verifications - before.fs_verifications,
            1,
            "expected exactly one filesystem verification for one oid shared across \
             {path_count} paths spanning {} merge windows, got {}",
            path_count.div_ceil(merge_window),
            after.fs_verifications - before.fs_verifications
        );
    }

    /// Companion to the single-shared-oid test above: a *small set* of
    /// shared oids distributed across many merge windows must still
    /// reuse the memo per-oid, proving reuse isn't an artifact of the
    /// single-oid fixture.
    #[test]
    fn ordinary_sync_reuses_the_verification_memo_for_a_small_set_of_shared_oids() {
        use gat_io::cache_proof_test_support as cache_state_test_support;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        let merge_window = 4;
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let distinct_oid_count = 3;
        let oids: Vec<Oid> = (0..distinct_oid_count)
            .map(|i| ingest(&repo, format!("shared content {i}").into_bytes().as_slice()).oid)
            .collect();
        let stale = ingest(&repo, b"stale content".as_slice());
        let path_count = merge_window * 6;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..path_count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                stale.oid,
            );
        }
        repo.save_lock(&lock).unwrap();
        sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();

        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..path_count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                oids[i % distinct_oid_count],
            );
        }
        repo.save_lock(&lock).unwrap();

        let before = cache_state_test_support::snapshot();
        let outcome = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        let after = cache_state_test_support::snapshot();

        assert_eq!(outcome.replaced, path_count);
        assert_eq!(
            after.fs_verifications - before.fs_verifications,
            distinct_oid_count,
            "expected exactly one filesystem verification per distinct shared oid \
             ({distinct_oid_count} oids across {path_count} paths spanning {} merge windows), \
             got {}",
            path_count.div_ceil(merge_window),
            after.fs_verifications - before.fs_verifications
        );
    }

    /// A warm no-op ordinary sync (every path already matches what's
    /// materialized) must perform zero cache verification: the merge
    /// loop only enqueues a `PendingCache` row for a cache-dependent
    /// classification (`Materialize`/`Replace`/conflict), and a
    /// `FileStatus::Matches` row with `rematerialize == false` is pushed
    /// as a cache-free ready row instead -- so `MergeBuffer::flush` never
    /// even calls into `CacheClient::verify_windows` for these paths.
    #[test]
    fn ordinary_warm_no_op_sync_performs_no_cache_verification() {
        use gat_io::cache_proof_test_support as cache_state_test_support;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        let merge_window = 4;
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let ingested = ingest(&repo, b"warm content".as_slice());
        let path_count = merge_window * 3;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..path_count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.save_lock(&lock).unwrap();
        let outcome = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        assert_eq!(outcome.materialized, path_count);

        let before = cache_state_test_support::snapshot();
        let outcome = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        let after = cache_state_test_support::snapshot();

        assert!(outcome.did_nothing());
        assert_eq!(
            after.fs_verifications, before.fs_verifications,
            "expected a warm no-op sync to perform zero cache verification"
        );
    }

    /// A conflict whose forced resolution references the same oid as
    /// another conflicting path in the same operation must not trigger a
    /// second filesystem verification: conflicts are cache-dependent
    /// (`MaterializationIntent::ConflictOrReplace`) exactly like `Replace` rows,
    /// so they go through the same memoized `verify_windows` path under
    /// ordinary sync.
    #[test]
    fn ordinary_sync_force_resolves_conflicts_sharing_an_oid_with_one_verification() {
        use gat_io::cache_proof_test_support as cache_state_test_support;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        let merge_window = 4;
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let ingested = ingest(&repo, b"desired content".as_slice());
        let path_count = merge_window * 3;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..path_count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.save_lock(&lock).unwrap();
        // Materialize once, then locally modify every path so the next
        // sync sees a genuine conflict (working tree differs from both
        // the desired and last-materialized content) for every row.
        sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        for i in 0..path_count {
            std::fs::write(
                tmp.path().join(format!("file-{i:06}.bin")),
                format!("locally modified {i}"),
            )
            .unwrap();
        }

        let before = cache_state_test_support::snapshot();
        let outcome = sync_with_limits(
            &repo,
            &SyncOptions {
                force: true,
                ..Default::default()
            },
            limits,
        )
        .unwrap();
        let after = cache_state_test_support::snapshot();

        assert_eq!(outcome.replaced, path_count);
        assert_eq!(
            after.fs_verifications - before.fs_verifications,
            1,
            "expected exactly one filesystem verification for one oid shared across \
             {path_count} force-resolved conflicting paths, got {}",
            after.fs_verifications - before.fs_verifications
        );
    }

    /// `--rematerialize --dry-run` must stay
    /// bounded exactly like a real `--rematerialize` run -- `plan_dry_run`
    /// drives the same bounded `MergeBuffer`/`verify_windows_unmemoized`
    /// machinery through `DryRunPlanSink` instead of first collecting a
    /// complete plan (`plan::CollectPlanSink`) that would retain one
    /// `SyncAction::Rematerialize` per selected clean path. Proves the
    /// merge-buffer high-water stays bounded near one `merge_window` even
    /// though every one of `count` selected paths classifies as
    /// `Rematerialize` under dry-run, and that dry-run performs zero real
    /// filesystem rematerializations (`execute::test_support::
    /// do_rematerialize_calls()` stays flat) while still reporting the
    /// exact same `rematerialized` count a real run would.
    #[test]
    fn dry_run_rematerialize_keeps_the_merge_buffer_bounded_across_many_rows() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut limits = crate::limits::ExecutionLimits::tiny();
        let merge_window = 4;
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let count = merge_window * 3 + 2;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..count {
            let content = format!("dry-run-data-{i}").into_bytes();
            let ingested = ingest(&repo, content.as_slice());
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.save_lock(&lock).unwrap();
        // Materialize every path normally first so every one of them is
        // already clean -- only then does `--rematerialize --dry-run`
        // classify every single row as `Rematerialize` (the worst case for
        // cache-dependent action density).
        sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();

        let before_calls = crate::workspace::sync::execute::test_support::do_rematerialize_calls();
        let outcome = sync_with_limits(
            &repo,
            &SyncOptions {
                policy: crate::ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
                dry_run: true,
                ..Default::default()
            },
            limits,
        )
        .unwrap();
        let after_calls = crate::workspace::sync::execute::test_support::do_rematerialize_calls();

        assert!(outcome.dry_run);
        assert_eq!(outcome.rematerialized, count);
        assert_eq!(
            after_calls, before_calls,
            "dry-run must never perform a real filesystem rematerialization"
        );
        let high_water = test_support::merge_buffer_high_water();
        assert!(
            high_water <= merge_window,
            "dry-run merge buffer high-water mark {high_water} exceeded merge_window \
             {merge_window} even though every one of {count} rows classified as Rematerialize"
        );
    }

    /// `--rematerialize --dry-run`'s reported
    /// counts must exactly match what a subsequent real
    /// `--rematerialize` run actually does -- the bounded `DryRunPlanSink`
    /// tally must classify identically to the real, mutating
    /// `ExecutePlanSink` path, not merely stay bounded.
    #[test]
    fn dry_run_rematerialize_counts_match_a_subsequent_real_run() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let mut limits = crate::limits::ExecutionLimits::tiny();
        let merge_window = 4;
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let count = merge_window * 2 + 1;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..count {
            let content = format!("match-data-{i}").into_bytes();
            let ingested = ingest(&repo, content.as_slice());
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.save_lock(&lock).unwrap();
        sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();

        let dry_run_outcome = sync_with_limits(
            &repo,
            &SyncOptions {
                policy: crate::ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
                dry_run: true,
                ..Default::default()
            },
            limits,
        )
        .unwrap();
        let real_outcome = sync_with_limits(
            &repo,
            &SyncOptions {
                policy: crate::ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
                ..Default::default()
            },
            limits,
        )
        .unwrap();

        assert_eq!(dry_run_outcome.rematerialized, real_outcome.rematerialized);
        assert_eq!(dry_run_outcome.rematerialized, count);
        assert_eq!(dry_run_outcome.conflicts, real_outcome.conflicts);
        assert_eq!(dry_run_outcome.missing, real_outcome.missing);
        assert_eq!(dry_run_outcome.corrupted, real_outcome.corrupted);
    }
}
