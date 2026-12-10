//! The sync engine: idempotent, state-based reconciliation between the
//! checked-out `gat.lock` (desired state), the last materialized state
//! (`.gat/state/state.sqlite3`, one row per working-tree path), and the
//! working tree. A Git hook, `gat sync`, and `gat pull` all run the same
//! algorithm, so hooks need no diffing logic of their own.
//!
//! [`plan()`] is the read-only planning API. The mutating entry point,
//! [`sync_from_snapshot`], consumes an already-acquired
//! [`crate::operation::Operation`] and never acquires repository authority
//! itself.
//!
//! - `plan` classifies every selected path by comparing `gat.lock`, the
//!   materialized state, and the working tree, touching disk only for
//!   read-only stats and hashes.
//! - `execute` applies classified actions; it is the only place that mutates
//!   the working tree and the materialized state.
//! - `desired_index` keeps the `SQLite` mirror of `gat.lock` current.

pub(crate) mod desired_index;
mod error;
mod execute;
pub(crate) mod plan;
#[cfg(test)]
mod test_fixtures;

use crate::excludes;
use crate::repository::Repository as Repo;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_core::progress::ProgressActivity;
use gat_core::progress::ProgressHandle;
use gat_io::LockStore;

#[cfg(any(test, feature = "test-support"))]
pub use desired_index::RefreshResult;
pub(crate) use error::Result;
pub use error::{
    CacheFailureKind, ExcludesFailureKind, FileStateFailureKind, FilesystemFailureKind,
    LockFailureKind, MutationAuthorityFailureKind, StateFailureKind, SyncError, SyncErrorKind,
    WorktreePathFailureKind,
};

use gat_io::StateStore;

/// Refresh the desired-state mirror from the checked-out `gat.lock`.
///
/// # Errors
///
/// Fails when the repository lock cannot be acquired, `gat.lock` is
/// unreadable or invalid, or the state database fails.
#[doc(hidden)]
pub fn refresh_desired_index(
    repo: &Repo,
    store: &mut StateStore,
) -> Result<desired_index::RefreshResult> {
    desired_index::refresh(repo, store)
}

/// How hard `plan` checks a working-tree file against the materialized
/// state before deciding to replace/remove it.
///
/// Validation is an explicit trade-off between speed and how much of the
/// working tree `plan` is allowed to inspect before deciding a path is
/// safe to replace/remove:
///
/// - [`Validation::Validate`] (the default) validates with a Git-style
///   stat cache: it stats the file first, proving
///   matches/mismatches cheaply when possible, and only hashes file
///   content when stat metadata is ambiguous (no recorded proof, or the
///   current stat doesn't exactly match it).
/// - [`Validation::TrustState`] is the explicit performance opt-in:
///   it performs zero working-tree access, trusting `gat.lock` plus the
///   materialized state as ground truth and intentionally not detecting
///   or repairing a manually deleted/modified file when the desired row
///   still matches what gat last materialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Validation {
    /// Validate the working tree with Git-style lazy stat-then-hash
    /// fallback logic.
    #[default]
    Validate,
    /// Trust `gat.lock` and the materialized state without touching the
    /// working tree at all.
    TrustState,
}

/// Requested reconciliation behavior. Rematerialization always validates the
/// working tree; trusting state cannot request it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationPolicy {
    /// Check the working tree using stat proofs and hash when needed.
    Validate {
        /// Recreate selected managed files using the current materialization
        /// strategy even when their desired content is unchanged.
        rematerialize: bool,
    },
    /// Trust the materialized ledger without accessing unchanged working files.
    /// A rebuilt ledger can still require validation at runtime.
    TrustState,
}

impl Default for ReconciliationPolicy {
    fn default() -> Self {
        Self::Validate {
            rematerialize: false,
        }
    }
}

impl ReconciliationPolicy {
    #[must_use]
    pub const fn validation(self) -> Validation {
        match self {
            Self::Validate { .. } => Validation::Validate,
            Self::TrustState => Validation::TrustState,
        }
    }

    #[must_use]
    pub const fn rematerialize(self) -> bool {
        matches!(
            self,
            Self::Validate {
                rematerialize: true
            }
        )
    }

    /// A rebuilt ledger is a runtime reason to validate even when trust was
    /// requested. This preserves rematerialization for already validated runs.
    const fn for_ledger(self, validation_required: bool) -> Self {
        match self {
            Self::TrustState if validation_required => Self::Validate {
                rematerialize: false,
            },
            other => other,
        }
    }
}

impl From<Validation> for ReconciliationPolicy {
    fn from(validation: Validation) -> Self {
        match validation {
            Validation::Validate => Self::default(),
            Validation::TrustState => Self::TrustState,
        }
    }
}

/// Inputs that control one sync run's planning and execution.
#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    /// The shared path + include/exclude selection restricting which
    /// tracked paths this sync run reconciles (like every other
    /// selection-aware command). See [`gat_core::selection::Selection`].
    pub selection: gat_core::selection::Selection,
    /// Overwrite/remove locally modified gat-managed files instead of
    /// leaving them as conflicts.
    pub force: bool,
    /// Plan only; never touch disk, excludes, or the materialized state.
    pub dry_run: bool,
    /// Validation and rematerialization policy, resolved before execution.
    /// A rebuilt materialized ledger can still require runtime validation.
    pub policy: ReconciliationPolicy,
}

/// A finite resolution for a locally modified path. The payload is the sole
/// source of path identity; corruption cannot be overridden by force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictResolution {
    Replace(Entry),
    Rematerialize(Entry),
    Remove(gat_core::lexical_path::GatPath),
    /// Force exposes the missing object without modifying the working file.
    MissingObject(Entry),
}

impl ConflictResolution {
    #[must_use]
    pub const fn path(&self) -> &gat_core::lexical_path::GatPath {
        match self {
            Self::Replace(entry) | Self::Rematerialize(entry) | Self::MissingObject(entry) => {
                &entry.path
            }
            Self::Remove(path) => path,
        }
    }

    fn into_action(self) -> SyncAction {
        match self {
            Self::Replace(entry) => SyncAction::Replace(entry),
            Self::Rematerialize(entry) => SyncAction::Rematerialize(entry),
            Self::Remove(path) => SyncAction::Remove(path),
            Self::MissingObject(Entry { path, oid }) => SyncAction::MissingObject { path, oid },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    /// Path has no working-tree file yet (or it was deleted); materialize
    /// the desired object.
    Materialize(Entry),
    /// Path exists, safely matches what was last materialized; replace it
    /// with the new desired object.
    Replace(Entry),
    /// Path is materialized but absent from `gat.lock`; remove
    /// the working-tree file.
    Remove(gat_core::lexical_path::GatPath),
    /// The desired object is already what was last materialized at this
    /// path, but the reconciliation policy asked to recreate it anyway
    /// using the current `cache.materialization_strategy`. Never emitted
    /// unless `rematerialize` is set -- an ordinary sync leaves an
    /// already-correct file untouched (no action at all).
    Rematerialize(Entry),
    /// The working-tree file differs from what Gat last materialized
    /// there, so acting on it (`resolution`) would discard a local edit.
    /// Left untouched unless `SyncOptions::force` is set.
    Conflict(ConflictResolution),
    /// Desired object isn't in the local cache; the working-tree file (if
    /// any) is left exactly as-is.
    MissingObject {
        path: gat_core::lexical_path::GatPath,
        oid: Oid,
    },
    /// The working file differs from what was last materialized *and* the
    /// cache object Gat would replace it with does not match its own
    /// oid -- the cache object itself is corrupted (common with hardlink/
    /// symlink modes, where a write "through" the working file actually
    /// lands on the shared cache object). Neither `--force` nor a plain
    /// conflict resolution can fix this: the correct bytes have to come
    /// from a remote (`gat sync --repair`).
    Corrupted {
        path: gat_core::lexical_path::GatPath,
        oid: Oid,
    },
}

impl SyncAction {
    #[must_use]
    pub const fn path(&self) -> &gat_core::lexical_path::GatPath {
        match self {
            Self::Materialize(entry) | Self::Replace(entry) | Self::Rematerialize(entry) => {
                &entry.path
            }
            Self::Remove(path)
            | Self::MissingObject { path, .. }
            | Self::Corrupted { path, .. } => path,
            Self::Conflict(resolution) => resolution.path(),
        }
    }
}

/// Ordered actions needed to reconcile the working tree with `gat.lock`.
#[derive(Debug, Clone, Default)]
pub struct SyncPlan {
    pub actions: Vec<SyncAction>,
}

/// Receives one classified reconciliation decision at a time, in the
/// desired/materialized merge's deterministic path order. The merge
/// itself (`plan::plan_into_sink`) never has to know whether its output is
/// being collected into a complete [`SyncPlan`] or applied immediately --
/// only which [`PlanSink`] implementation it was handed.
///
/// - `plan::CollectPlanSink` collects a complete [`SyncPlan`] for the
///   read-only planning API.
/// - [`execute::ExecutePlanSink`] applies each action (and persists each
///   stat refresh) as it arrives, in bounded batches, for mutating sync.
/// - [`execute::DryRunPlanSink`] tallies a preview outcome.
pub(crate) trait PlanSink {
    /// Consume one classified action, in merge order.
    fn action(&mut self, action: SyncAction) -> Result<()>;
    /// Consume one validated stat-proof refresh discovered while planning,
    /// for a path that needs no action.
    fn state_mutation(&mut self, mutation: gat_io::StateMutation) -> Result<()>;
}

/// What kept a desired file from being published. Gat never removes it, even
/// under `--force`: it may hold data gat does not manage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Obstruction {
    /// A directory occupies the path and still holds entries after this run's
    /// removals.
    Directory,
    /// A non-directory, such as an unmanaged file, occupies one of the path's
    /// parent directories.
    Ancestor,
}

impl Obstruction {
    const fn from_worktree(obstruction: gat_io::WorktreeObstruction) -> Self {
        match obstruction {
            gat_io::WorktreeObstruction::Directory => Self::Directory,
            gat_io::WorktreeObstruction::Ancestor => Self::Ancestor,
        }
    }
}

/// Summary of what a sync run did, or would do under `--dry-run`.
#[derive(Debug, Clone, Default)]
pub struct SyncOutcome {
    pub materialized: usize,
    pub replaced: usize,
    pub removed: usize,
    /// How many already-correct managed files were (or, under
    /// `--dry-run`, would be) recreated by `--rematerialize`. Distinct
    /// from `replaced`: the desired content/OID never changed here, only
    /// the on-disk representation (copy/reflink/hardlink/symlink).
    pub rematerialized: usize,
    pub conflicts: Vec<gat_core::lexical_path::GatPath>,
    /// Desired paths left unpublished, in path order, because something gat
    /// does not manage is in the way. Unlike `conflicts`, `--force` cannot
    /// resolve these.
    pub obstructed: Vec<(gat_core::lexical_path::GatPath, Obstruction)>,
    pub missing: Vec<(gat_core::lexical_path::GatPath, Oid)>,
    /// Paths where the working file diverged *and* the cache object gat
    /// would have replaced it with is itself corrupted -- not fixable by
    /// `--force` (which would just write back the same bad bytes); needs
    /// `gat sync --repair`.
    pub corrupted: Vec<(gat_core::lexical_path::GatPath, Oid)>,
    pub dry_run: bool,
    /// Whether the gat-managed block in `.git/info/exclude` changed (or,
    /// under `--dry-run`, would change) to match `gat.lock`. Computed from
    /// `gat.lock` alone, independent of the unresolved paths
    /// above -- excludes describe what gat manages, not whether every file
    /// was actually materialized.
    pub excludes_changed: bool,
    /// How many paths are (or, under `--dry-run`, would be) in the
    /// gat-managed exclude block.
    pub excludes_count: usize,
}

#[cfg(test)]
impl SyncOutcome {
    #[must_use]
    pub fn did_nothing(&self) -> bool {
        self.materialized == 0
            && self.replaced == 0
            && self.removed == 0
            && self.rematerialized == 0
            && self.is_clean()
    }
}

impl SyncOutcome {
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
            && self.obstructed.is_empty()
            && self.missing.is_empty()
            && self.corrupted.is_empty()
    }
}

/// Read-only sync planning: compares `gat.lock`, the materialized state,
/// and the working tree and returns the resulting [`SyncPlan`] without
/// touching disk beyond read-only stats/hashes. Used directly by
/// `--dry-run` and by any caller that needs to inspect a plan before
/// deciding whether to apply it; the mutating path
/// ([`sync_from_snapshot`]) drives the same underlying merge/decision
/// procedure through a bounded execution sink instead of collecting it.
pub fn plan(
    repo: &Repo,
    selection: &gat_core::selection::Selection,
    validation: Validation,
) -> Result<SyncPlan> {
    plan::plan(repo, selection, validation)
}

/// Reconcile a fixture repository using a fresh operation snapshot.
#[cfg(test)]
pub(crate) fn sync(repo: &Repo, opts: &SyncOptions) -> Result<SyncOutcome> {
    sync_in_session(repo, opts, crate::session::Session::for_test())
}

/// Like [`sync`], with test-chosen resource bounds instead of the production
/// defaults.
#[cfg(test)]
pub(crate) fn sync_with_limits(
    repo: &Repo,
    opts: &SyncOptions,
    limits: crate::limits::ExecutionLimits,
) -> Result<SyncOutcome> {
    sync_in_session(repo, opts, crate::session::Session::with_limits(limits))
}

#[cfg(test)]
fn sync_in_session(
    repo: &Repo,
    opts: &SyncOptions,
    session: crate::session::Session,
) -> Result<SyncOutcome> {
    let cfg = repo.load_config().expect("load test repository config");
    let desired_revision = repo
        .current_desired_revision()
        .expect("observe test desired revision");
    let snapshot = crate::snapshot::Snapshot::new(repo.snapshot_input(cfg, desired_revision))
        .expect("build test operation snapshot");
    let mut operation = crate::operation::Operation::new(repo, snapshot, session);
    sync_from_snapshot(&mut operation, opts, None)
}

fn set_phase(progress: Option<&ProgressHandle>, activity: ProgressActivity) {
    if let Some(progress) = progress {
        progress.set_activity(activity);
    }
}

/// Reconcile the working tree with `gat.lock` on an already-acquired
/// [`crate::operation::Operation`]: the sole mutating entry point, used by
/// `gat sync`, `gat pull`, and every installed Git hook.
///
/// `--dry-run` plans read-only and never acquires mutation authority. A real
/// reconciliation proceeds only through `Operation::mutate`, the single
/// mutation gate, which revalidates the captured desired revision. Callers
/// reuse one `Operation` across a repair-capable sync's two calls, so both
/// observe one coherent generation and session.
///
/// # Errors
///
/// Fails when mutation authority, the desired or materialized state, the
/// cache, the working tree, or `.git/info/exclude` cannot be read or
/// updated. Per-path conflicts, missing objects, and corruption are reported
/// in [`SyncOutcome`] instead.
pub fn sync_from_snapshot(
    operation: &mut crate::operation::Operation<'_>,
    opts: &SyncOptions,
    progress: Option<&gat_core::progress::ProgressHandle>,
) -> Result<SyncOutcome> {
    if opts.dry_run {
        return plan_dry_run(operation, opts, progress);
    }
    let mut guard = operation.mutate()?;
    execute_mutating_sync(&mut guard, opts, progress)
}

/// `--dry-run`'s read-only path: it never registers cache usage, creates or
/// writes the materialized-state database, or persists a desired-mirror
/// refresh. A missing or outdated state database counts as empty (see
/// `StateStore::open_if_exists`), and the desired side comes from a freshly
/// loaded `gat.lock`.
fn plan_dry_run(
    operation: &mut crate::operation::Operation<'_>,
    opts: &SyncOptions,
    progress: Option<&gat_core::progress::ProgressHandle>,
) -> Result<SyncOutcome> {
    let (repo, snapshot, session) = operation.split_for_sync();
    let cfg = snapshot.config();
    let cache_root = snapshot.cache_root();
    let merge_window = session.limits().sync.merge_window;

    set_phase(progress, ProgressActivity::LoadingMaterializedState);
    let store = StateStore::open_if_exists(repo.layout())?;
    // `gat system repair state` can rebuild the materialized ledger without
    // proving it reflects the working tree and records that in the database.
    // While the flag is set, trust-state reconciliation must validate.
    let policy = opts
        .policy
        .for_ledger(store.as_ref().is_some_and(StateStore::validation_required));
    set_phase(progress, ProgressActivity::LoadingTrackedState);
    let desired_lock = LockStore::load_repository(repo.layout())?;
    set_phase(progress, ProgressActivity::ValidatingWorkingTree);
    // Tally while streaming: collecting a plan would retain one action per
    // selected path (every path under `--rematerialize`) just to count it.
    let mut sink = execute::DryRunPlanSink::new(repo, opts.force);
    session
        .cache_session_mut()
        .sync_scoped_cache(cache_root, |cache| {
            plan::plan_into_sink(
                repo,
                cache,
                plan::DesiredSource::Lock {
                    store: store.as_ref(),
                    lock: &desired_lock,
                },
                &opts.selection,
                policy,
                merge_window,
                &mut sink,
            )
        })?;
    set_phase(progress, ProgressActivity::PlanningChanges);
    let mut outcome = sink.finish()?;
    let excludes_status =
        excludes::sync_from_lock_with_config(repo, &desired_lock, true, cfg).map_err(Box::new)?;
    outcome.excludes_changed = excludes_status.changed;
    outcome.excludes_count = excludes_status.count;
    Ok(outcome)
}

/// The mutating reconciliation phase. The lock-held, revision-validated
/// `crate::mutation::MutationGuard` is its only source of configuration,
/// cache, and limits.
fn execute_mutating_sync(
    guard: &mut crate::mutation::MutationGuard<'_, '_>,
    opts: &SyncOptions,
    progress: Option<&gat_core::progress::ProgressHandle>,
) -> Result<SyncOutcome> {
    // `Operation::repo` returns the operation's `&'repo Repo`, independent
    // of the guard borrow, so the guard stays free for the identity check.
    let repo = guard.operation().repo();
    set_phase(progress, ProgressActivity::LoadingMaterializedState);
    let mut store = StateStore::open(repo.layout())?;

    // Both branches below stream from the desired mirror. Refresh it once
    // and prove it matches the guard's revalidated revision before any
    // working-tree or materialized-state mutation.
    set_phase(progress, ProgressActivity::LoadingTrackedState);
    let refreshed = desired_index::refresh(repo, &mut store)?;
    guard
        .require_desired_identity(refreshed.desired_identity)
        .map_err(crate::repository_state::DesiredRevisionError::from)?;

    let (repo, snapshot, session) = guard.operation_mut().split_for_sync();
    let cfg = snapshot.config();
    let cache_root = snapshot.cache_root();
    let mode = snapshot.materialization_strategy();
    let sync_window = session.limits().sync.dirty_window.get();
    let merge_window = session.limits().sync.merge_window;

    // Same rebuilt-ledger downgrade as the dry-run path; the flag was loaded
    // when the store opened.
    let policy = opts.policy.for_ledger(store.validation_required());
    let validation = policy.validation();

    // Trust-state fast path: plan only the dirty rows of the desired mirror.
    // The path scope is a lexical range over the dirty index; selection
    // globs are matched in Rust against just those candidates. Rows stream
    // in keyset-paginated chunks of `SyncLimits::dirty_window`, and each
    // chunk is applied before the next is fetched, so memory stays bounded
    // regardless of how many paths are dirty. All chunks share one execution
    // sink, so a publication obstructed by a directory can wait for removals
    // from a later chunk; it writes through a second connection while
    // `store` pages the dirty rows.
    if validation == Validation::TrustState {
        let scope = opts.selection.scope_path();
        let mut write_store = StateStore::open(repo.layout())?;
        let mut outcome = session
            .cache_session_mut()
            .sync_scoped_cache(cache_root, |cache| {
                execute::ExecutePlanSink::new(repo, cache, mode, &mut write_store, opts.force).run(
                    |sink| {
                        let mut after: Option<gat_core::lexical_path::GatPath> = None;
                        loop {
                            let rows = store.dirty_rows_in_scope_after(
                                scope,
                                after.as_ref(),
                                sync_window,
                            )?;
                            if rows.is_empty() {
                                break;
                            }
                            #[cfg(any(test, feature = "test-support"))]
                            test_support::record_dirty_rows(rows.len());
                            after = Some(rows[rows.len() - 1].path.clone());
                            let actions = plan::plan_from_dirty_rows(cache, rows, &opts.selection)?;
                            set_phase(progress, ProgressActivity::ApplyingChanges);
                            for action in actions {
                                sink.action(action)?;
                            }
                        }
                        Ok(())
                    },
                )
            })?;

        // The managed exclude block depends on the whole desired set and
        // `git.ignore_patterns`, never on this run's selection.
        let status =
            excludes::sync_from_store_fast_path(repo, &mut store, cfg).map_err(Box::new)?;
        outcome.excludes_changed = status.changed;
        outcome.excludes_count = status.count;
        return Ok(outcome);
    }

    // Validation walks every selected path, streaming desired rows from the
    // refreshed mirror rather than reparsing `gat.lock`. Each classified
    // action is applied as it arrives. The sink writes through a second
    // connection because `store` stays borrowed by the streaming reads; WAL
    // lets one writer and readers share the database.
    set_phase(progress, ProgressActivity::ReconcilingWorkingTree);
    let mut write_store = StateStore::open(repo.layout())?;
    let mut outcome = session
        .cache_session_mut()
        .sync_scoped_cache(cache_root, |cache| {
            execute::ExecutePlanSink::new(repo, cache, mode, &mut write_store, opts.force).run(
                |sink| {
                    plan::plan_into_sink(
                        repo,
                        cache,
                        plan::DesiredSource::Store(&store),
                        &opts.selection,
                        policy,
                        merge_window,
                        sink,
                    )
                },
            )
        })?;
    let excludes_status =
        excludes::sync_from_store_fast_path(repo, &mut store, cfg).map_err(Box::new)?;
    outcome.excludes_changed = excludes_status.changed;
    outcome.excludes_count = excludes_status.count;
    // Only a clean, unrestricted validated sync has proven every managed
    // path, re-establishing the ledger as trustworthy.
    if opts.selection.is_unrestricted() && outcome.is_clean() && store.validation_required() {
        store.set_validation_required(false)?;
    }
    Ok(outcome)
}

/// Instrumentation for the trust-state dirty-row cursor.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static DIRTY_ROWS_HIGH_WATER: Cell<usize> = const { Cell::new(0) };
    }

    /// Records one `dirty_rows_in_scope_after` chunk's row count, for a
    /// structural test to assert it never exceeds the configured
    /// `sync_dirty_window`.
    pub(crate) fn record_dirty_rows(size: usize) {
        DIRTY_ROWS_HIGH_WATER.with(|c| c.set(c.get().max(size)));
    }

    pub fn dirty_rows_high_water() -> usize {
        DIRTY_ROWS_HIGH_WATER.with(Cell::get)
    }

    #[must_use]
    pub fn do_rematerialize_calls() -> usize {
        super::execute::test_support::do_rematerialize_calls()
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::{repo_at, track};
    use super::*;
    use crate::repository_mutation::load_materialized_for_test;
    use crate::test_harness::git_repo;
    use gat_core::lexical_path::GatPath;
    use gat_core::oid::Oid;
    use std::path::Path;

    fn trust_state_opts() -> SyncOptions {
        SyncOptions {
            policy: ReconciliationPolicy::TrustState,
            ..Default::default()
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
        let repo = repo_at(&tmp);
        track(&repo, "a.bin", b"hello");

        let outcome = sync(
            &repo,
            &SyncOptions {
                policy: ReconciliationPolicy::TrustState,
                dry_run: true,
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
        let repo = repo_at(&tmp);
        track(&repo, "a.bin", b"hello");
        sync(&repo, &trust_state_opts()).unwrap();
        let database = tmp.path().join(".gat/state/state.sqlite3");
        assert!(database.exists());
        let db_bytes_before = std::fs::read(&database).unwrap();

        track(&repo, "b.bin", b"world");
        let outcome = sync(
            &repo,
            &SyncOptions {
                policy: ReconciliationPolicy::TrustState,
                dry_run: true,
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
        let repo = repo_at(&tmp);
        track(&repo, "a.bin", b"hello");
        sync(&repo, &trust_state_opts()).unwrap();

        let outcome = sync(&repo, &SyncOptions::default()).unwrap();

        assert!(outcome.did_nothing());
    }

    /// A warm validated sync streams desired rows from the refreshed mirror
    /// and must not read `gat.lock` content. Revoking read permission keeps
    /// `stat` working while any `open` would fail.
    #[cfg(unix)]
    #[test]
    fn warm_validated_sync_does_not_read_gat_lock_content() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = git_repo();
        let repo = repo_at(&tmp);
        track(&repo, "a.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();

        // The flat shard's post-write proof describes exactly the bytes
        // just written, so it's immediately reusable -- no separate
        // settling sync is needed before this stat-only check.
        let lock_path = tmp.path().join("gat.lock");

        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let restore = scopeguard(&lock_path);

        let outcome = sync(&repo, &SyncOptions::default()).unwrap();
        drop(restore);

        assert!(outcome.did_nothing());
    }

    #[cfg(unix)]
    fn scopeguard(path: &Path) -> impl Drop + '_ {
        struct Guard<'a>(&'a Path);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o644));
            }
        }
        Guard(path)
    }

    /// A warm validated sync must confirm `.git/info/exclude` from its stat
    /// proof alone. Revoking read permission keeps `stat` working while any
    /// `open` would fail.
    #[cfg(unix)]
    #[test]
    fn warm_validated_sync_does_not_read_git_info_exclude_content() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = git_repo();
        let repo = repo_at(&tmp);
        track(&repo, "a.bin", b"hello");
        sync(&repo, &SyncOptions::default()).unwrap();

        let exclude_path = tmp.path().join(".git").join("info").join("exclude");
        assert!(
            exclude_path.is_file(),
            "the first sync must have materialized a gat-managed exclude block"
        );

        // The first sync's post-write proof describes exactly the bytes
        // just written, so it's immediately reusable -- no separate
        // settling sync is needed before a truly stat-only tier-1 hit.
        std::fs::set_permissions(&exclude_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let restore = scopeguard(&exclude_path);

        let outcome = sync(&repo, &SyncOptions::default()).unwrap();
        drop(restore);

        assert!(outcome.did_nothing());
        assert!(
            !outcome.excludes_changed,
            "a warm default sync must confirm the exclude block unchanged via tier 1, \
             the same zero-read fast path Validation::TrustState uses"
        );
    }

    #[test]
    fn validation_defaults_to_validate() {
        assert_eq!(Validation::default(), Validation::Validate);
        assert_eq!(
            SyncOptions::default().policy.validation(),
            Validation::Validate
        );
    }

    /// While `gat system repair state`'s validation-required flag is set
    /// in the materialized-state database, `Validation::TrustState` must
    /// be transparently downgraded to `Validation::Validate` (see
    /// `sync_from_snapshot`) rather than trusting a materialized ledger
    /// gat itself just admitted it can't vouch for -- a locally modified
    /// file must surface as a conflict, not be silently left
    /// alone/overwritten by the trust-state fast path.
    #[test]
    fn trust_state_is_downgraded_to_validate_while_validation_required_is_set() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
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
            Validation::TrustState,
        )
        .unwrap();
        assert!(
            matches!(planned.actions.as_slice(), [SyncAction::Conflict(_)]),
            "standalone planning must also honor the rebuilt-ledger flag"
        );

        for dry_run in [true, false] {
            let outcome = sync(
                &repo,
                &SyncOptions {
                    dry_run,
                    ..trust_state_opts()
                },
            )
            .unwrap();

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
        let repo = repo_at(&tmp);
        track(&repo, "file.bin", b"data");
        assert!(StateStore::open_if_exists(repo.layout()).unwrap().is_none());
        let planned = plan(
            &repo,
            &gat_core::selection::Selection::root(),
            Validation::Validate,
        )
        .unwrap();
        assert!(matches!(
            planned.actions.as_slice(),
            [SyncAction::Materialize(_)]
        ));
        assert!(StateStore::open_if_exists(repo.layout()).unwrap().is_none());
        assert!(!tmp.path().join("file.bin").exists());
    }

    /// A full, unrestricted `Validation::Validate` sync re-establishes
    /// trust in the materialized ledger and clears the validation-required
    /// flag, so a later `Validation::TrustState` sync may resume trusting
    /// it.
    #[test]
    fn a_full_validated_sync_clears_the_validation_required_flag() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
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

    /// A clean, unscoped `Validation::TrustState` sync (the fast path) must
    /// record an exclude fingerprint that matches the current desired
    /// lock set/`git.ignore_patterns`, so the *next* clean sync can
    /// skip exclude regeneration -- and, crucially, skip loading the
    /// full desired lock entirely.
    #[test]
    fn clean_sync_records_an_exclude_fingerprint_matching_current_desired_state() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
        track(&repo, "a.bin", b"hello");

        sync(&repo, &trust_state_opts()).unwrap();

        let mut store = StateStore::open(repo.layout()).unwrap();
        let cfg = repo.load_config().unwrap();
        let expected = crate::excludes::fingerprint(
            &store.desired_fingerprint().unwrap(),
            cfg.git.effective_ignore_patterns(),
        );
        // The write just happened, and its post-write proof describes
        // exactly the bytes just written, so it is recorded immediately
        // -- either a stat-proof match or a content-confirmed match is
        // acceptable, but the fast path must never fall back to a full
        // rebuild.
        let record = store.exclude_record().unwrap();
        assert_eq!(record.fingerprint(), Some(expected));
        assert_eq!(record.count(), 1);
        let outcome = crate::excludes::sync_from_store_fast_path(&repo, &mut store, &cfg).unwrap();
        assert!(
            !outcome.changed,
            "expected a fast-path match, not a rebuild"
        );
        assert_eq!(outcome.count, 1);
    }

    /// The trust-state counterpart of the validated exclude test above:
    /// reading the whole file on every sync would be O(tracked paths).
    #[test]
    #[cfg(unix)]
    fn clean_sync_does_not_read_the_exclude_file_once_its_stat_is_safely_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = git_repo();
        let repo = repo_at(&tmp);
        track(&repo, "a.bin", b"hello");
        sync(&repo, &trust_state_opts()).unwrap();

        let exclude_path = tmp.path().join(".git/info/exclude");
        std::fs::set_permissions(&exclude_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let restore = scopeguard(&exclude_path);

        let outcome = sync(&repo, &trust_state_opts()).unwrap();
        drop(restore);

        assert!(!outcome.excludes_changed);
    }

    /// Changing `git.ignore_patterns` between syncs must still trigger
    /// a full exclude rebuild on the next clean sync, even though
    /// nothing in `gat.lock` itself changed -- the fingerprint has to
    /// fold in exclude inputs, not just the desired lock set.
    #[test]
    fn sync_regenerates_excludes_after_ignore_patterns_change_alone() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
        track(&repo, "data/a.bin", b"hello");
        sync(&repo, &trust_state_opts()).unwrap();
        let before = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(before.contains("data/a.bin"));

        let mut cfg = repo.load_config().unwrap();
        cfg.git.ignore_patterns = Some(vec![
            gat_core::git_ignore::GitIgnorePattern::parse("/data/").unwrap(),
        ]);
        repo.save_config(&cfg).unwrap();

        sync(&repo, &trust_state_opts()).unwrap();

        let after = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(after.contains("/data/"));
        assert!(
            !after.contains("data/a.bin"),
            "the exact rule should be suppressed once the pattern covers it"
        );
    }

    /// The exclude fingerprint alone only proves the *inputs* that would
    /// regenerate `.git/info/exclude` are unchanged; deleting the file
    /// between two otherwise-clean syncs must still trigger a rebuild,
    /// not be masked by an unchanged fingerprint.
    #[test]
    fn sync_rewrites_info_exclude_after_it_was_deleted_between_clean_syncs() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
        track(&repo, "a.bin", b"hello");
        sync(&repo, &trust_state_opts()).unwrap();
        let exclude_path = tmp.path().join(".git/info/exclude");
        assert!(exclude_path.exists());

        std::fs::remove_file(&exclude_path).unwrap();

        sync(&repo, &trust_state_opts()).unwrap();

        let text = std::fs::read_to_string(&exclude_path).unwrap();
        assert!(text.contains("a.bin"));
    }

    /// Externally editing/removing gat's managed block (while leaving the
    /// file itself in place) must also be detected and repaired, not
    /// masked by an unchanged desired-lock/`git.ignore_patterns`
    /// fingerprint.
    #[test]
    fn sync_repairs_an_externally_modified_managed_block() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
        track(&repo, "a.bin", b"hello");
        sync(&repo, &trust_state_opts()).unwrap();
        let exclude_path = tmp.path().join(".git/info/exclude");

        // Simulate external tampering: drop the whole file's content down
        // to something without Gat's managed block.
        std::fs::write(&exclude_path, "# hand-edited, no gat block\n").unwrap();

        sync(&repo, &trust_state_opts()).unwrap();

        let text = std::fs::read_to_string(&exclude_path).unwrap();
        assert!(text.contains("a.bin"));
        assert!(text.contains("# hand-edited, no gat block"));
    }

    #[test]
    fn concurrent_sync_attempts_do_not_corrupt_state() {
        let tmp = git_repo();
        let repo = std::sync::Arc::new(repo_at(&tmp));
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
                            error::MutationAuthorityFailureKind::RepositoryLocked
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
            gat_core::lexical_path::GatPath::parse_canonical("a.bin").unwrap(),
            gat_core::oid::Oid::from_hex(&"0".repeat(64)).unwrap(),
        ));
        assert!(!outcome.is_clean());
        assert!(!outcome.did_nothing());
    }

    /// Ingests `count` distinct, content-addressed test files in
    /// parallel (each call is independently fsync'd durability I/O, the
    /// dominant cost of seeding a large fixture) and returns each file's
    /// index alongside its resulting oid, in index order.
    fn ingest_many_test_files(cache_root: &gat_io::CacheRoot, count: usize) -> Vec<(usize, Oid)> {
        use rayon::prelude::*;
        let writer = cache_root.writer();
        let mut ingested: Vec<(usize, Oid)> = (0..count)
            .into_par_iter()
            .map(|i| {
                let content = format!("data-{i}").into_bytes();
                let ingested = writer.ingest(content.as_slice()).unwrap().0;
                (i, ingested.oid)
            })
            .collect();
        ingested.sort_unstable_by_key(|(i, _)| *i);
        ingested
    }

    /// A fresh trust-state sync spanning several dirty-row chunks must
    /// materialize and persist every path, exercising keyset pagination
    /// and per-chunk flushing together. Paths share one object to keep the
    /// fixture small.
    #[test]
    fn fresh_sync_beyond_one_dirty_chunk_materializes_every_path() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
        let mut limits = crate::limits::ExecutionLimits::tiny();
        let dirty_window = 3;
        limits.sync.dirty_window = std::num::NonZeroUsize::new(dirty_window).unwrap();
        let count = dirty_window * 2 + 1;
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
        repo.save_lock(&lock).unwrap();

        let outcome = sync_with_limits(&repo, &trust_state_opts(), limits).unwrap();
        assert_eq!(outcome.materialized, count);
        assert!(outcome.is_clean());

        for i in 0..count {
            assert_eq!(
                std::fs::read(tmp.path().join(format!("file-{i:06}.bin"))).unwrap(),
                b"data"
            );
        }

        // The reconciliation mirror must agree there is nothing left
        // dirty -- confirms every chunk's batch was actually persisted,
        // not just written to disk.
        let store = StateStore::open(repo.layout()).unwrap();
        assert!(!store.has_dirty().unwrap());

        // A second sync must be a true no-op.
        let outcome = sync_with_limits(&repo, &trust_state_opts(), limits).unwrap();
        assert!(outcome.did_nothing());
    }

    #[cfg(unix)]
    #[test]
    fn planner_failure_flushes_mutations_from_an_earlier_window() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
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
        let cfg = repo.load_config().unwrap();
        let revision = repo.current_desired_revision().unwrap();
        let snapshot = crate::snapshot::Snapshot::new(repo.snapshot_input(cfg, revision)).unwrap();
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(1).unwrap();
        let mut operation = crate::operation::Operation::new(
            &repo,
            snapshot,
            crate::session::Session::with_limits(limits),
        );
        let error = sync_from_snapshot(&mut operation, &SyncOptions::default(), None).unwrap_err();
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

    /// `sync_dirty_window` and `sync_merge_window` tune independently: a
    /// `Validation::TrustState` sync uses only the dirty-row cursor, so a
    /// fixture spanning several dirty windows but below one merge window
    /// must still materialize completely.
    #[test]
    fn sync_dirty_window_and_merge_window_tune_independently_under_trust_state() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.dirty_window = std::num::NonZeroUsize::new(3).unwrap();
        limits.sync.merge_window = std::num::NonZeroUsize::new(11).unwrap();
        // Sized against the *larger* of the two so a dirty-window-only
        // path (`TrustState`) is forced across several dirty chunks while
        // staying far below the merge window -- if the merge window were
        // silently governing this path instead, this count would still
        // fit in a single merge-window-sized batch and the test would not
        // distinguish the two resources.
        let count = limits.sync.dirty_window.get() * 4 + 1;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for (i, oid) in ingest_many_test_files(&repo.resolved_cache_root().unwrap(), count) {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                oid,
            );
        }
        repo.save_lock(&lock).unwrap();

        let outcome = sync_with_limits(&repo, &trust_state_opts(), limits).unwrap();
        assert_eq!(outcome.materialized, count);
        assert!(outcome.is_clean());
        for i in 0..count {
            assert_eq!(
                std::fs::read(tmp.path().join(format!("file-{i:06}.bin"))).unwrap(),
                format!("data-{i}").as_bytes()
            );
        }
    }

    /// The trust-state dirty-row cursor never retains more than one
    /// `sync_dirty_window` of rows, even across several chunks.
    #[test]
    fn sync_dirty_window_high_water_never_exceeds_the_configured_window() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.dirty_window = std::num::NonZeroUsize::new(4).unwrap();
        let count = limits.sync.dirty_window.get() * 5 + 1;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for (i, oid) in ingest_many_test_files(&repo.resolved_cache_root().unwrap(), count) {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                oid,
            );
        }
        repo.save_lock(&lock).unwrap();

        let outcome = sync_with_limits(&repo, &trust_state_opts(), limits).unwrap();
        assert_eq!(outcome.materialized, count);
        assert!(
            test_support::dirty_rows_high_water() <= limits.sync.dirty_window.get(),
            "dirty-row high-water {} exceeded sync_dirty_window {}",
            test_support::dirty_rows_high_water(),
            limits.sync.dirty_window
        );
    }

    /// The `Validation::Validate` counterpart of the test above: the
    /// desired/materialized merge (governed by `sync_merge_window`) with a
    /// fixture sized against the merge window proves `sync_dirty_window`
    /// has no bearing on the merge path.
    #[test]
    fn sync_dirty_window_and_merge_window_tune_independently_under_validate() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.dirty_window = std::num::NonZeroUsize::new(11).unwrap();
        limits.sync.merge_window = std::num::NonZeroUsize::new(3).unwrap();
        let count = limits.sync.merge_window.get() * 4 + 1;
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for (i, oid) in ingest_many_test_files(&repo.resolved_cache_root().unwrap(), count) {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                oid,
            );
        }
        repo.save_lock(&lock).unwrap();

        let outcome = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        assert_eq!(outcome.materialized, count);
        assert!(outcome.is_clean());
        for i in 0..count {
            assert_eq!(
                std::fs::read(tmp.path().join(format!("file-{i:06}.bin"))).unwrap(),
                format!("data-{i}").as_bytes()
            );
        }
    }

    /// A fresh validated sync spanning several merge windows must
    /// materialize and durably persist every path. Paths share one object
    /// to keep the fixture small.
    #[test]
    fn fresh_validated_sync_beyond_one_merge_batch_materializes_every_path() {
        let tmp = git_repo();
        let repo = repo_at(&tmp);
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
        repo.save_lock(&lock).unwrap();

        let outcome = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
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
        let outcome = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();
        assert!(outcome.did_nothing());
    }
}
