//! The sync engine: idempotent, state-based reconciliation between the
//! checked-out `gat.lock` (desired state), the last materialized state
//! (`.gat/state/state.sqlite3`, one row per working-tree path), and the
//! working tree. A Git hook, `gat sync`, and `gat pull` all run the same
//! algorithm, so hooks need no diffing logic of their own.
//!
//! [`SyncPass`] coordinates local reconciliation and optional transfers
//! on an already-acquired [`crate::operation::Operation`]. [`PreviewState`]
//! plans the same work without mutation authority.
//!
//! - `plan` classifies every selected path by comparing `gat.lock`, the
//!   materialized state, and the working tree. Execution can recover
//!   missing cache objects during validation. Preview never publishes.
//! - `pass` can prepare cache objects and invalidate disproved stat metadata
//!   before a transfer. Only `execute` changes files and their recorded OIDs.

mod error;
pub(crate) mod execute;
mod follow_up;
mod outcome;
mod pass;
pub(crate) mod plan;
mod preview;
mod progress;
#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod tests;

use crate::gitignore;
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_core::progress::ProgressActivity;
use gat_core::progress::ProgressHandle;

pub(crate) use error::Result;
pub use error::{
    CacheFailureKind, FileStateFailureKind, MutationAuthorityFailureKind, SyncError, SyncErrorKind,
    WorktreePathFailureKind,
};
use execute::execute_plan;
pub use outcome::{Obstruction, SyncOutcome};
pub use pass::{SyncPass, SyncTransfers};
pub(crate) use preview::PreviewState;
use progress::{FileCredits, PathDisposition, SyncProgress, set_phase};
#[cfg(test)]
pub(crate) use test_fixtures::sync;

use gat_io::StateStore;

/// Which selected paths reconciliation checks. Every path it checks is first
/// compared with its recorded stat and hashed only when that proves nothing.
/// Rematerialization checks every path; trusting state cannot request it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationPolicy {
    /// Check every path.
    Validate {
        /// Recreate selected managed files using the current materialization
        /// strategy even when their desired content is unchanged.
        rematerialize: bool,
    },
    /// Check only paths whose desired content differs from what Gat last
    /// materialized there, missing external edits and deletions of the rest.
    /// A rebuilt ledger can still require a full check at runtime.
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
    /// Whether unchanged paths go unchecked.
    pub(crate) const fn trusts_state(self) -> bool {
        matches!(self, Self::TrustState)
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
    pub(crate) const fn for_ledger(self, validation_required: bool) -> Self {
        match self {
            Self::TrustState if validation_required => Self::Validate {
                rematerialize: false,
            },
            other => other,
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
    /// Validation and rematerialization policy, resolved before execution.
    /// A rebuilt materialized ledger can still require runtime validation.
    pub policy: ReconciliationPolicy,
}

/// Why a desired object is published at its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishKind {
    /// Path has no working-tree file yet (or it was deleted).
    Materialize,
    /// Path exists and safely matches what was last materialized; the
    /// desired object differs from it.
    Replace,
    /// The desired object is already what was last materialized at this
    /// path, but the reconciliation policy asked to recreate it anyway
    /// using the current `cache.materialization_strategy`. Never planned
    /// unless `rematerialize` is set -- an ordinary sync leaves an
    /// already-correct file untouched (no action at all).
    Rematerialize,
}

/// Writing the verified desired object `entry` to its working-tree path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Publication {
    kind: PublishKind,
    entry: Entry,
    /// Absent only for a conflict that force resolves.
    guard: Option<gat_io::WorktreeGuard>,
}

impl Publication {
    #[must_use]
    const fn path(&self) -> &GatPath {
        &self.entry.path
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SyncAction {
    /// Publish the desired object at its path.
    Publish(Publication),
    /// Path is materialized but absent from `gat.lock`; remove
    /// the working-tree file.
    Remove {
        path: GatPath,
        guard: Option<gat_io::WorktreeGuard>,
    },
    /// Path is materialized but absent from `gat.lock`, and validation found
    /// its managed file already gone: absent, replaced by a directory, or
    /// beneath a non-directory. Only the materialized-state row is dropped;
    /// the working tree is never touched, so a file created after planning
    /// survives. Counted as removed.
    Forget(GatPath),
    /// A decision sync reports instead of changing the path.
    Unresolved(Unresolved),
}

/// A path sync reports instead of changing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unresolved {
    /// Desired object isn't in the local cache; the working-tree file (if
    /// any) is left exactly as-is.
    MissingObject { path: GatPath, oid: Oid },
    /// The working file differs from what was last materialized *and* the
    /// cache object Gat would replace it with does not match its own
    /// oid -- the cache object itself is corrupted (common with hardlink/
    /// symlink modes, where a write "through" the working file actually
    /// lands on the shared cache object). Neither `--force` nor a plain
    /// conflict resolution can fix this: the correct bytes have to come
    /// from a remote (`gat sync --repair`).
    Corrupted { path: GatPath, oid: Oid },
    /// Reconciliation would discard a local edit without force.
    Conflict(GatPath),
}

impl Unresolved {
    #[must_use]
    const fn path(&self) -> &GatPath {
        match self {
            Self::MissingObject { path, .. } | Self::Corrupted { path, .. } => path,
            Self::Conflict(path) => path,
        }
    }
}

impl SyncAction {
    #[must_use]
    const fn path(&self) -> &GatPath {
        match self {
            Self::Publish(publication) => publication.path(),
            Self::Remove { path, .. } | Self::Forget(path) => path,
            Self::Unresolved(unresolved) => unresolved.path(),
        }
    }
}

#[cfg(test)]
impl SyncAction {
    const fn remove(path: GatPath) -> Self {
        Self::Remove { path, guard: None }
    }

    const fn materialize(entry: Entry) -> Self {
        Self::Publish(Publication {
            kind: PublishKind::Materialize,
            entry,
            guard: None,
        })
    }

    const fn replace(entry: Entry) -> Self {
        Self::Publish(Publication {
            kind: PublishKind::Replace,
            entry,
            guard: None,
        })
    }

    const fn rematerialize(entry: Entry) -> Self {
        Self::Publish(Publication {
            kind: PublishKind::Rematerialize,
            entry,
            guard: None,
        })
    }
}

/// Whether a path at or after `prefix` in path order can still be `prefix`
/// itself or lie beneath it. Paths beneath `prefix` sort contiguously after
/// it, preceded only by siblings that extend it with a byte below `/`.
fn may_contain_later(prefix: &GatPath, path: &GatPath) -> bool {
    path.as_str()
        .strip_prefix(prefix.as_str())
        .is_some_and(|rest| rest.bytes().next().is_none_or(|byte| byte <= b'/'))
}

/// Receives one classified reconciliation decision at a time, in the
/// desired/materialized merge's deterministic path order. The merge
/// itself (`plan::plan_into_sink`) never has to know whether its output is
/// being collected or applied immediately -- only which [`PlanSink`]
/// implementation it was handed.
///
/// - [`execute::ExecutePlanSink`] applies each action (and persists each
///   stat refresh) as it arrives, in bounded batches, for mutating sync.
/// - `preview::DryRunPlanSink` tallies a preview outcome.
/// - `plan::CollectPlanSink` collects a plan for tests to inspect.
trait PlanSink {
    fn recovery_mode(&self) -> gat_io::RecoveryMode {
        gat_io::RecoveryMode::Preview
    }

    fn recovered(&mut self, _count: usize) {}

    /// The preparation pass counts cache publications as they complete.
    fn recovery_progress(&self) -> Option<&ProgressHandle> {
        None
    }

    /// One result per desired path, in the same order as the applying pass.
    fn prepared(&mut self, _credited: bool, _status: gat_io::ObjectVerification) {}

    /// The physical ancestor is being retired under a different name.
    fn retiring_alias(&mut self, _parent: &GatPath) {}

    /// Only the ordered cursor can close a subtree. A later alias can
    /// be retired early without advancing past intervening removals.
    fn advance(&mut self, _next: &GatPath) -> Result<()> {
        Ok(())
    }

    fn apply(&mut self, action: SyncAction) -> Result<PathDisposition>;

    fn action(&mut self, action: SyncAction) -> Result<PathDisposition> {
        self.advance(action.path())?;
        self.apply(action)
    }

    /// Consume one path that needs no action, with the stat-proof refresh
    /// validation discovered for it, if any.
    fn unchanged(&mut self, refresh: Option<gat_io::StateMutation>) -> Result<()>;
}

/// Workers finish proven matches. The ordered merge finishes all other
/// paths except those the caller may still need to fetch or repair.
struct PlanTarget<'a> {
    force: bool,
    sink: &'a mut dyn PlanSink,
    progress: Option<SyncProgress<'a>>,
}

impl PlanTarget<'_> {
    fn desired(&mut self, action: SyncAction) -> Result<()> {
        if self
            .progress
            .as_mut()
            .is_some_and(|progress| progress.already_counted(action.path()))
        {
            return self.sink.action(action).map(drop);
        }
        self.action(action)
    }

    fn action(&mut self, action: SyncAction) -> Result<()> {
        let disposition = self.sink.action(action)?;
        self.credit(disposition);
        Ok(())
    }

    fn retire_alias(&mut self, parent: &GatPath, early: Option<SyncAction>) -> Result<()> {
        if let Some(action) = early {
            let disposition = self.sink.apply(action)?;
            self.credit(disposition);
        }
        self.sink.retiring_alias(parent);
        Ok(())
    }

    fn credit(&self, disposition: PathDisposition) {
        if let Some(progress) = &self.progress {
            progress.finish(disposition);
        }
    }

    fn unchanged(&mut self, change: Option<gat_io::StateMutation>) -> Result<()> {
        self.sink.unchanged(change)?;
        self.credit(PathDisposition::Complete);
        Ok(())
    }
}

/// One local reconciliation pass without transfers or their retry.
///
/// # Errors
///
/// As [`SyncPass::begin`].
#[cfg(any(test, feature = "test-support"))]
pub fn sync_from_snapshot(
    operation: &mut crate::operation::Operation<'_>,
    opts: &SyncOptions,
    progress: Option<&ProgressHandle>,
) -> Result<SyncOutcome> {
    apply_sync(operation, opts, progress.map(SyncProgress::all), 0).map(|(outcome, _)| outcome)
}

/// Apply one pass under mutation authority, which revalidates the captured
/// desired revision. A failure carries the work completed before it.
fn apply_sync(
    operation: &mut crate::operation::Operation<'_>,
    opts: &SyncOptions,
    progress: Option<SyncProgress<'_>>,
    recovered: usize,
) -> Result<(SyncOutcome, Option<FileCredits>)> {
    let mut guard = operation.mutate(progress.map(|progress| progress.files))?;
    let mut outcome = SyncOutcome {
        recovered,
        ..SyncOutcome::default()
    };
    match execute_mutating_sync(&mut guard, opts, progress, &mut outcome) {
        Ok(credits) => Ok((outcome, credits)),
        Err(error) => Err(error.after(outcome)),
    }
}

/// The mutating reconciliation phase. The guard is its only source of
/// configuration, desired rows, cache, and limits.
fn execute_mutating_sync(
    guard: &mut crate::operation::MutationGuard<'_, '_>,
    opts: &SyncOptions,
    counting: Option<SyncProgress<'_>>,
    outcome: &mut SyncOutcome,
) -> Result<Option<FileCredits>> {
    let progress = counting.map(|p| p.files);
    let crate::operation::MutationGuard {
        operation, store, ..
    } = guard;
    let repo = operation.repo();
    let merge_window = operation.limits().sync.merge_window;
    // Same rebuilt-ledger downgrade as the dry-run path; the flag was loaded
    // when the store opened.
    let policy = opts.policy.for_ledger(store.validation_required());
    let checkout = plan::Checkout::new(store, &opts.selection, None);

    // Stream rows from the refreshed mirror rather than reparsing `gat.lock`.
    set_phase(progress, ProgressActivity::ReconcilingWorkingTree);
    let resolved = execute_plan(
        operation,
        &checkout,
        opts.force,
        outcome,
        counting,
        |cache, sink| {
            plan::plan_into_sink(
                repo,
                cache,
                plan::DesiredSource::Store(&checkout),
                policy,
                merge_window,
                sink,
            )
        },
    )?;
    let credits = follow_up::retry_local(resolved, operation, store, opts, counting, outcome)?;

    // The managed `.gitignore` block depends on the whole desired set and
    // `git.ignore_patterns`, never on this run's selection.
    outcome.gitignore =
        gitignore::reconcile_proven(repo, &mut store.gitignore_state(), operation.config(), &[])?;
    finish_validation(opts, outcome, store)?;
    Ok(credits)
}

/// A dirty-row scan cannot prove paths it never visited. Local conflicts
/// can outlive a cache rebuild without requiring a second full cache scan.
fn finish_validation(
    opts: &SyncOptions,
    outcome: &SyncOutcome,
    store: &mut StateStore,
) -> Result<()> {
    let policy = opts.policy.for_ledger(store.validation_required());
    if !opts.selection.is_unrestricted() || policy.trusts_state() {
        return Ok(());
    }
    if outcome.missing.is_empty() && outcome.corrupted.is_empty() {
        store.finish_cache_rebuild()?;
    }
    if outcome.is_clean() && store.validation_required() {
        store.set_validation_required(false)?;
    }
    Ok(())
}
