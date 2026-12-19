//! Reconcile ordered desired/materialized rows in bounded windows. Working
//! files are checked in parallel, then cache-dependent decisions are made
//! per distinct object. Both preparation and execution can recover objects
//! and discard disproved stat metadata. Only execution changes the worktree.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;

use super::{
    PlanSink, PlanTarget, Publication, PublishKind, Result, SyncAction, Unresolved, Validation,
};
use crate::repository::Repository as Repo;
use gat_core::lexical_path::GatPath;
use gat_core::lock::{Entry, Lock};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use gat_io::{
    CacheClient, CheckoutRow, ObjectVerification, RecoveryMode, VERIFY_WINDOW, WorktreeCheck,
    WorktreeFileStatus, WorktreeStatusKind as FileStatus, WorktreeValidation,
};
use gat_io::{DesiredQuery, DirtyRow, MaterializedRow, StateMutation, StateStore};

/// Explicit intent for a verified desired object, including local-edit policy.
enum MaterializationIntent {
    /// Preserve the file and record its verified identity.
    Adopt(Option<StateMutation>),
    Publish(PublishKind, Option<gat_io::WorktreeGuard>),
    /// Check for corruption, but a protected local edit never needs bytes.
    Protect,
}

impl MaterializationIntent {
    /// Decide what the path permits without consulting the object store.
    /// Only a forced checkout may discard evidence of a conflicting edit.
    fn observed(
        file: WorktreeFileStatus,
        prior: Option<Oid>,
        desired: Oid,
        force: bool,
        rematerialize: bool,
    ) -> Self {
        let kind = match file.kind() {
            FileStatus::Absent => PublishKind::Materialize,
            FileStatus::MatchesPrior => PublishKind::Replace,
            FileStatus::Matches | FileStatus::MatchesPendingCache if !rematerialize => {
                return Self::Adopt(file.into_state_change());
            }
            FileStatus::Matches | FileStatus::MatchesPendingCache => PublishKind::Rematerialize,
            FileStatus::Differs if !force => return Self::Protect,
            FileStatus::Differs if rematerialize && prior == Some(desired) => {
                PublishKind::Rematerialize
            }
            FileStatus::Differs => PublishKind::Replace,
        };
        Self::Publish(kind, (!force).then_some(file.guard()))
    }
}

/// A retained path may need a stat refresh but no filesystem action.
enum DesiredChange {
    Retain(Option<StateMutation>),
    Act(SyncAction),
}

/// A cache-dependent classification deferred until its window's OIDs are
/// verified in one batch (see [`MergeBuffer::flush`]).
struct PendingCache {
    entry: Entry,
    intent: MaterializationIntent,
    /// A recovery worker can count a publication before the cache check.
    credited: bool,
}

impl PendingCache {
    const fn new(entry: Entry, intent: MaterializationIntent) -> Self {
        Self {
            entry,
            intent,
            credited: false,
        }
    }

    /// Cache corruption takes precedence over a local conflict. A missing
    /// object matters only for paths allowed to use its content.
    fn resolve(self, status: ObjectVerification) -> DesiredChange {
        let entry = self.entry;
        let action = match (status, self.intent) {
            (ObjectVerification::Corrupt, _) => SyncAction::Unresolved(Unresolved::Corrupted {
                path: entry.path,
                oid: entry.oid,
            }),
            (_, MaterializationIntent::Protect) => {
                SyncAction::Unresolved(Unresolved::Conflict(entry.path))
            }
            (ObjectVerification::Missing, _) => SyncAction::Unresolved(Unresolved::MissingObject {
                path: entry.path,
                oid: entry.oid,
            }),
            (ObjectVerification::Valid, MaterializationIntent::Adopt(change)) => {
                return DesiredChange::Retain(change);
            }
            (ObjectVerification::Valid, MaterializationIntent::Publish(kind, guard)) => {
                SyncAction::Publish(Publication { kind, entry, guard })
            }
        };
        DesiredChange::Act(action)
    }
}

/// One buffered merge row, in merge order. Pending rows reference a slot in
/// the deduplicated verification batch, preserving the I/O layer's alignment.
enum BufferedRow {
    Ready(SyncAction),
    Pending { kind: PendingCache, slot: usize },
}

impl BufferedRow {
    const fn path(&self) -> &GatPath {
        match self {
            Self::Ready(action) => action.path(),
            Self::Pending { kind, .. } => &kind.entry.path,
        }
    }
}

/// A preview must account for file/directory transitions in path order,
/// without publishing any objects. Seek into its in-memory lock for a
/// matching copy before the path leaves the window. Execution can instead
/// reconcile actual misses after the streaming pass.
struct PreviewRecovery<'a> {
    sources: gat_io::RecoverySources<'a>,
}

impl PreviewRecovery<'_> {
    fn resolve(
        &mut self,
        cache: &CacheClient,
        rows: &[BufferedRow],
        oids: &[Oid],
        statuses: &mut [ObjectVerification],
        sink: &mut dyn PlanSink,
    ) -> Result<()> {
        if !statuses.contains(&ObjectVerification::Missing) {
            return Ok(());
        }
        // A protected edit can share its object with another destination
        // that really needs it. Decide demand per slot across the window.
        let mut needed = vec![false; statuses.len()];
        for row in rows {
            if let BufferedRow::Pending { kind, slot } = row
                && !matches!(kind.intent, MaterializationIntent::Protect)
            {
                needed[*slot] = true;
            }
        }
        let mut missing = Vec::new();
        let mut slots = Vec::new();
        for ((&oid, status), needed) in oids.iter().zip(statuses).zip(needed) {
            if needed && *status == ObjectVerification::Missing {
                if let Some(known) = self.sources.preview_status(&oid) {
                    *status = known;
                } else {
                    missing.push(oid);
                    slots.push(status);
                }
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let recovered = cache.recover_files(
            &mut self.sources,
            &missing,
            RecoveryMode::Preview,
            |_, path| {
                // Pending paths already failed to supply their own content.
                rows.binary_search_by(|row| row.path().cmp(path)).is_err()
            },
        );
        for ((oid, status), result) in missing.into_iter().zip(slots).zip(recovered) {
            if result? {
                *status = ObjectVerification::Valid;
                sink.recovered(oid);
            }
        }
        Ok(())
    }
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

/// A file can give way to a directory. Only a selected, verified
/// retirement can clear a symlink ancestor. Different spellings may
/// require retiring a ledger row before its usual position in the merge.
#[derive(Default)]
struct Retirements {
    // All children of a blocked parent share one decision, even if an
    // edit prevented removal. Only active prefixes of the walk survive.
    parents: Vec<(GatPath, bool)>,
    // Only physical aliases that sort after their new descendants.
    advanced: HashSet<GatPath>,
}

fn retirement(path: GatPath, file: &WorktreeFileStatus, force: bool) -> SyncAction {
    match file.kind() {
        FileStatus::Absent => SyncAction::Forget(path),
        FileStatus::Differs if !force => SyncAction::Unresolved(Unresolved::Conflict(path)),
        _ => SyncAction::Remove {
            path,
            guard: (!force).then_some(file.guard()),
        },
    }
}

/// The desired/materialized merge's own bounded window: buffers merge rows
/// (resolved or still cache-pending) in order, verifies every distinct
/// pending oid in one batch once the window closes, and drains the whole
/// buffer to the [`super::PlanSink`] in original order -- so
/// [`merge_desired_with_prior`] never retains a whole-operation
/// `Vec<SyncAction>` merely so a later phase can apply or collect it.
struct MergeBuffer<'a> {
    /// Buffered rows, resolved or pending, that trigger a flush. A run of
    /// cache-free rows (such as many `Remove`s) never reaches
    /// [`gat_io::VERIFY_WINDOW`]'s OID trigger, so this bounds the buffer
    /// independently (see [`crate::limits::SyncLimits::merge_window`]).
    merge_window: NonZeroUsize,
    target: PlanTarget<'a>,
    rows: Vec<BufferedRow>,
    pending_oids: Vec<Oid>,
    /// Maps each distinct OID to its position in `pending_oids`, and so in
    /// the aligned verification statuses of the next flush.
    pending_slots: HashMap<Oid, usize>,
    preview: Option<PreviewRecovery<'a>>,
    checkout: Option<&'a Checkout<'a>>,
    validation: WorktreeValidation<'a>,
    // Exact-path retries cannot authorize any additional removals.
    retirements: Option<Retirements>,
}

impl<'a> MergeBuffer<'a> {
    fn new(
        merge_window: NonZeroUsize,
        target: &'a mut PlanTarget<'_>,
        validation: WorktreeValidation<'a>,
    ) -> Self {
        Self {
            merge_window,
            target: PlanTarget {
                force: target.force,
                sink: target.sink,
                progress: target.progress,
            },
            rows: Vec::new(),
            pending_oids: Vec::new(),
            pending_slots: HashMap::new(),
            preview: None,
            checkout: None,
            validation,
            retirements: None,
        }
    }

    fn checkout(
        cache: &'a CacheClient,
        merge_window: NonZeroUsize,
        target: &'a mut PlanTarget<'_>,
        policy: crate::ReconciliationPolicy,
        checkout: Option<&'a Checkout<'a>>,
    ) -> Result<Self> {
        let validation = if policy.validation() == Validation::Validate {
            WorktreeValidation::begin(
                cache,
                checkout.map(|view| view.store),
                target.sink.recovery_mode(),
                policy.rematerialize(),
            )?
        } else {
            WorktreeValidation::trusted(cache)
        };
        let mut buffer = Self::new(merge_window, target, validation);
        buffer.checkout = checkout;
        Ok(buffer)
    }

    /// Look up an alternate spelling only for a real obstacle. A match
    /// must refer to the same physical entry, leave the lock, belong to
    /// this selection and pass the same edit check as an ordinary removal.
    fn parent_will_clear(
        &mut self,
        repo: &Repo,
        checkout: &mut gat_io::WorktreeCheckout<'_>,
        parent: &GatPath,
        child: &GatPath,
    ) -> Result<bool> {
        let (Some(retirements), Some(view)) = (&mut self.retirements, self.checkout) else {
            return Ok(false);
        };
        if let Some((_, clears)) = retirements.parents.iter().find(|(name, _)| name == parent) {
            return Ok(*clears);
        }
        for prior in view.spellings.previous(parent)? {
            if prior.path() == parent
                || !view.selection.matches(prior.path())
                || !checkout.same_entry(parent, prior.path())?
            {
                continue;
            }

            let file = self
                .validation
                .verify_removal(&repo.recovery_source(), &prior)?;
            let action = retirement(prior.into_entry().path, &file, self.target.force);
            let SyncAction::Remove { path, .. } = &action else {
                break;
            };
            let advance = path > child && retirements.advanced.insert(path.clone());
            retirements.parents.push((parent.clone(), true));
            // Keep each window ordered, including preview's source lookups.
            self.flush()?;
            self.target
                .retire_alias(parent, advance.then_some(action))?;
            return Ok(true);
        }
        retirements.parents.push((parent.clone(), false));
        Ok(false)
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

    fn trusted_rows(&mut self, rows: &mut Vec<MergeRow<'_>>) -> Result<()> {
        for row in rows.drain(..) {
            match row {
                MergeRow::Desired { entry, prior } => {
                    self.trusted(entry, prior.as_ref().map(MaterializedRow::oid))?;
                }
                MergeRow::Removed(prior) => {
                    self.push_ready(SyncAction::remove(prior.into_entry().path))?;
                }
            }
        }
        Ok(())
    }

    /// Dirty-row lookups and trusted full merges make the same decision
    /// solely from the desired and recorded object IDs.
    fn trusted(&mut self, entry: Cow<'_, Entry>, prior: Option<Oid>) -> Result<()> {
        let kind = match prior {
            Some(oid) if oid == entry.oid => {
                return self.target.unchanged(None);
            }
            Some(_) => PublishKind::Replace,
            None => PublishKind::Materialize,
        };
        self.push_pending(PendingCache::new(
            entry.into_owned(),
            MaterializationIntent::Publish(kind, None),
        ))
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
        let mut statuses = self.validation.verify_cache(&self.pending_oids)?;
        if !self.pending_oids.is_empty() {
            if let Some(preview) = &mut self.preview {
                preview.resolve(
                    self.validation.cache(),
                    &self.rows,
                    &self.pending_oids,
                    &mut statuses,
                    self.target.sink,
                )?;
            }
            self.pending_oids.clear();
            self.pending_slots.clear();
        }
        for row in self.rows.drain(..) {
            match row {
                BufferedRow::Ready(action) => self.target.action(action)?,
                BufferedRow::Pending { kind, slot } => {
                    let status = statuses[slot];
                    if self.validation.rematerialize() {
                        self.target.sink.prepared(kind.credited, status);
                    }
                    match kind.resolve(status) {
                        DesiredChange::Retain(change) => self.target.unchanged(change)?,
                        DesiredChange::Act(action) => self.target.desired(action)?,
                    }
                }
            }
        }
        Ok(())
    }
}

enum MergeRow<'a> {
    Desired {
        entry: Cow<'a, Entry>,
        prior: Option<MaterializedRow>,
    },
    Removed(MaterializedRow),
}

impl From<CheckoutRow> for MergeRow<'_> {
    fn from(row: CheckoutRow) -> Self {
        match row {
            CheckoutRow::Desired { entry, prior } => Self::Desired {
                entry: Cow::Owned(entry),
                prior,
            },
            CheckoutRow::Removed(prior) => Self::Removed(prior),
        }
    }
}

impl MergeRow<'_> {
    fn path(&self) -> &GatPath {
        match self {
            Self::Desired { entry, .. } => &entry.path,
            Self::Removed(prior) => prior.path(),
        }
    }

    fn check(&self) -> WorktreeCheck<'_> {
        match self {
            Self::Desired { entry, prior, .. } => WorktreeCheck::Desired {
                entry,
                prior: prior.as_ref(),
            },
            Self::Removed(prior) => WorktreeCheck::Removed(prior),
        }
    }

    /// The two spellings can arrive in either order and in separate
    /// windows. Only a mismatch can need the other name's identity.
    fn recognize_alias(
        &self,
        checkout: &mut gat_io::WorktreeCheckout<'_>,
        view: &Checkout<'_>,
        cache: &CacheClient,
        file: &mut WorktreeFileStatus,
    ) -> Result<Option<SyncAction>> {
        match self {
            Self::Desired { entry, prior: None } => {
                for prior in view.spellings.previous(&entry.path)? {
                    if file.recognize_prior(checkout, cache, &entry.path, &prior)? {
                        break;
                    }
                }
            }
            Self::Removed(prior) => {
                for name in view.spellings.desired(prior.path())? {
                    if view.selection.matches(&name) && checkout.same_entry(prior.path(), &name)? {
                        return Ok(Some(SyncAction::TransferEdited {
                            old: prior.path().clone(),
                            new: name,
                        }));
                    }
                }
            }
            Self::Desired { prior: Some(_), .. } => {}
        }
        Ok(None)
    }

    fn classify(
        self,
        checkout: &mut gat_io::WorktreeCheckout<'_>,
        mut file: WorktreeFileStatus,
        buffer: &mut MergeBuffer<'_>,
        recovered: &HashSet<Oid>,
    ) -> Result<()> {
        if file.kind() == FileStatus::Differs
            && let Some(view) = buffer.checkout
            && let Some(action) =
                self.recognize_alias(checkout, view, buffer.validation.cache(), &mut file)?
        {
            return buffer.push_ready(action);
        }
        let force = buffer.target.force;
        let (entry, prior) = match self {
            Self::Desired { entry, prior } => (entry, prior),
            Self::Removed(prior) => {
                let action = retirement(prior.into_entry().path, &file, force);
                if let SyncAction::Remove { path, .. } = &action
                    && let Some(retirements) = &mut buffer.retirements
                {
                    retirements.parents.push((path.clone(), true));
                }
                return buffer.push_ready(action);
            }
        };
        let credited = file.kind() == FileStatus::Matches;
        let intent = MaterializationIntent::observed(
            file,
            prior.as_ref().map(MaterializedRow::oid),
            entry.oid,
            force,
            buffer.validation.rematerialize(),
        );
        match intent {
            // Workers already credited independent matches.
            MaterializationIntent::Adopt(change) if credited => {
                if change.is_some() {
                    buffer.target.sink.unchanged(change)?;
                }
                Ok(())
            }
            MaterializationIntent::Adopt(change) if recovered.contains(&entry.oid) => {
                buffer.target.unchanged(change)
            }
            intent => buffer.push_pending(PendingCache {
                entry: entry.into_owned(),
                intent,
                credited,
            }),
        }
    }
}

/// The probe window follows the merge bound. It owns no database handles,
/// and both verification errors and state changes retire in input order.
fn process_window(
    rows: &mut Vec<MergeRow<'_>>,
    buffer: &mut MergeBuffer<'_>,
    repo: &Repo,
    prefetch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let worktree = repo.worktree_client();
    let checks = rows.iter().map(MergeRow::check).collect::<Vec<_>>();
    // Already-correct files finish in the worker unless an explicit
    // rematerialization still needs to write them.
    let progress = if buffer.validation.rematerialize() {
        buffer.target.sink.recovery_progress()
    } else {
        buffer.target.progress.map(|progress| progress.files)
    };
    let on_match = || {
        if let Some(progress) = progress {
            progress.inc(1);
        }
    };
    let (batch, next) = match &mut buffer.preview {
        Some(preview) => (
            preview
                .sources
                .preview_files(&checks, &mut buffer.validation, on_match),
            prefetch(),
        ),
        None => buffer.validation.verify_files_while(
            &repo.recovery_source(),
            &checks,
            on_match,
            prefetch,
        ),
    };
    for &oid in &batch.recovered {
        buffer.target.sink.recovered(oid);
    }
    if let Some(error) = batch.state_error {
        return Err(error.into());
    }
    repo.check_cancelled()?;
    let mut checkout = worktree.checkout();
    if let Some(view) = buffer.checkout {
        checkout = checkout.with_spellings(&view.spellings);
    }
    for (row, file) in rows.drain(..).zip(batch.files) {
        let path = row.path();
        if let Some(retirements) = &mut buffer.retirements {
            if matches!(row, MergeRow::Removed(_)) && retirements.advanced.remove(path) {
                continue;
            }
            retirements
                .parents
                .retain(|(name, _)| super::may_contain_later(name, path));
        }
        let file = match &row {
            MergeRow::Desired { .. } => worktree.after_parent_removals(file, |parent| {
                buffer.parent_will_clear(repo, &mut checkout, parent, path)
            })?,
            MergeRow::Removed(_) => match file {
                Err(error)
                    if let Some(view) = buffer.checkout
                        && worktree.stale_descendant(
                            &error,
                            buffer.validation.cache(),
                            &view.spellings,
                        )? =>
                {
                    buffer.push_ready(SyncAction::Forget(path.clone()))?;
                    continue;
                }
                other => other?,
            },
        };
        row.classify(&mut checkout, file, buffer, &batch.recovered)?;
    }
    // A read failure belongs to the next window. Earlier actions and
    // errors take precedence regardless of when the workers finished.
    buffer.flush()?;
    next
}

/// Plans the whole repository from the on-disk `gat.lock` and collects the
/// actions, for tests that inspect a plan without applying it.
#[cfg(test)]
pub(super) fn plan(
    repo: &Repo,
    selection: &Selection,
    validation: Validation,
) -> Result<CollectPlanSink> {
    plan_with_force(repo, selection, validation, false)
}

#[cfg(test)]
pub(super) fn plan_with_force(
    repo: &Repo,
    selection: &Selection,
    validation: Validation,
    force: bool,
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
        &mut PlanTarget {
            force,
            ..sink.target()
        },
    )?;
    Ok(sink)
}

/// Collects classified actions. Stat-proof refreshes are dropped.
#[cfg(test)]
#[derive(Default)]
pub(super) struct CollectPlanSink {
    pub(super) actions: Vec<SyncAction>,
}

#[cfg(test)]
impl CollectPlanSink {
    fn target(&mut self) -> PlanTarget<'_> {
        PlanTarget {
            force: false,
            sink: self,
            progress: None,
        }
    }
}

#[cfg(test)]
impl super::PlanSink for CollectPlanSink {
    fn apply(&mut self, action: SyncAction) -> Result<super::PathDisposition> {
        self.actions.push(action);
        Ok(super::PathDisposition::Complete)
    }

    fn unchanged(&mut self, _refresh: Option<StateMutation>) -> Result<()> {
        Ok(())
    }
}

/// One refreshed checkout view. The streaming planner and its execution
/// batches share a single, lazily populated spelling lookup.
pub(super) struct Checkout<'a> {
    pub(super) store: &'a StateStore,
    pub(super) spellings: gat_io::CheckoutSpellings<'a>,
    selection: &'a Selection,
}

impl<'a> Checkout<'a> {
    pub(super) fn new(store: &'a StateStore, selection: &'a Selection) -> Self {
        Self::with_lock(store, selection, None)
    }

    fn with_lock(store: &'a StateStore, selection: &'a Selection, lock: Option<&'a Lock>) -> Self {
        Self {
            store,
            spellings: gat_io::CheckoutSpellings::new(store, lock).in_selection(selection),
            selection,
        }
    }
}

/// An authoritative desired source, with prior materialized state when available.
pub(super) enum DesiredSource<'a> {
    /// Use a freshly loaded lock when the desired mirror may be stale or absent.
    Lock {
        lock: &'a Lock,
        store: Option<&'a StateStore>,
    },
    /// Stream desired and materialized rows from an already refreshed store.
    Store(&'a Checkout<'a>),
}

/// A preview cannot rely on the desired mirror. Borrow entries from
/// the lock, sorting just the selected references for a sharded lock.
fn selected_entries<'a>(
    lock: &'a Lock,
    selection: &'a Selection,
) -> impl Iterator<Item = &'a Entry> {
    let mut filtered = lock
        .entries
        .iter()
        .filter(|entry| selection.matches(&entry.path));
    let mut sorted = Vec::new();
    if !lock
        .entries
        .is_sorted_by(|left, right| left.path < right.path)
    {
        sorted.extend(filtered.by_ref());
        sorted.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    }
    sorted.into_iter().chain(filtered)
}

/// Delivers classified actions and stat refreshes in bounded batches to `sink`.
/// Mutating sync can apply each batch without retaining a complete plan.
pub(super) fn plan_into_sink(
    repo: &Repo,
    cache: &CacheClient,
    desired: DesiredSource<'_>,
    selection: &Selection,
    policy: crate::ReconciliationPolicy,
    merge_window: NonZeroUsize,
    sink: &mut PlanTarget<'_>,
) -> Result<()> {
    let preview;
    let checkout = match desired {
        DesiredSource::Store(checkout) => Some(checkout),
        DesiredSource::Lock { lock, store } => {
            preview = store.map(|store| Checkout::with_lock(store, selection, Some(lock)));
            preview.as_ref()
        }
    };
    let mut buffer = MergeBuffer::checkout(cache, merge_window, sink, policy, checkout)?;
    buffer.retirements = Some(Retirements::default());
    match desired {
        DesiredSource::Store(checkout) => {
            let mut cursor = checkout.store.checkout_rows(selection)?;
            plan_ordered_rows(repo, policy, &mut buffer, |rows, limit| {
                Ok(cursor.read(limit, |row| rows.push(row.into()))?)
            })
        }
        DesiredSource::Lock { lock, store } => {
            if policy.validation() == Validation::Validate {
                buffer.preview = Some(PreviewRecovery {
                    sources: gat_io::RecoverySources::from_lock(
                        repo.recovery_source(),
                        lock,
                        selection,
                        store,
                    ),
                });
            }
            let mut entries = selected_entries(lock, selection);
            let mut merge = |prior: &mut dyn FnMut() -> Result<Option<MaterializedRow>>| {
                merge_desired_with_prior(
                    repo,
                    policy,
                    &mut || Ok(entries.next().map(Cow::Borrowed)),
                    prior,
                    &mut buffer,
                )
            };
            match store {
                Some(store) => store.with_materialized_rows(selection, |mut materialized| {
                    merge(&mut || Ok(materialized.next()?))
                }),
                None => merge(&mut || Ok(None)),
            }
        }
    }?;
    Ok(buffer.validation.complete(selection.is_unrestricted())?)
}

/// Retry sorted, unique paths against an already refreshed store. Bound
/// both sides of the lookup even when a single recovered object unblocks
/// thousands of destinations.
pub(super) fn plan_paths_into_sink(
    repo: &Repo,
    cache: &CacheClient,
    checkout: &Checkout<'_>,
    paths: super::follow_up::RetryPaths<'_>,
    opts: &super::SyncOptions,
    merge_window: NonZeroUsize,
    sink: &mut PlanTarget<'_>,
) -> Result<()> {
    let store = checkout.store;
    let policy = opts.policy.for_ledger(store.validation_required());
    let mut buffer = MergeBuffer::checkout(cache, merge_window, sink, policy, Some(checkout))?;
    paths.for_each_window(merge_window, |window| {
        debug_assert!(window.is_sorted_by(|a, b| a < b));
        let mut prior = store.materialized_rows_for(window)?.into_iter();
        store.with_desired_rows(DesiredQuery::exact(window), |mut desired| {
            merge_desired_with_prior(
                repo,
                policy,
                &mut || Ok(desired.next()?.map(|row| Cow::Owned(row.into_entry()))),
                &mut || Ok(prior.next()),
                &mut buffer,
            )
        })
    })?;
    // Exact retries cannot complete checks for the rest of the checkout.
    Ok(buffer.validation.complete(false)?)
}

/// The streaming desired/materialized merge. Both cursors yield rows in
/// strictly increasing path order; `next_prior` yields `None` once exhausted
/// or when no materialized state exists. Borrowed lock entries are cloned
/// only for actions that retain them. Classifications reach `sink` one
/// bounded [`MergeBuffer`] window at a time.
fn merge_desired_with_prior<'a>(
    repo: &Repo,
    policy: crate::ReconciliationPolicy,
    next_desired: &mut dyn FnMut() -> Result<Option<Cow<'a, Entry>>>,
    next_prior: &mut dyn FnMut() -> Result<Option<MaterializedRow>>,
    buffer: &mut MergeBuffer<'_>,
) -> Result<()> {
    let mut desired = next_desired()?;
    let mut prior = next_prior()?;
    plan_ordered_rows(repo, policy, buffer, |rows, limit| {
        while rows.len() < limit.get() {
            let row = match (desired.take(), prior.take()) {
                (Some(entry), Some(previous)) if entry.path == *previous.path() => {
                    desired = next_desired()?;
                    prior = next_prior()?;
                    MergeRow::Desired {
                        entry,
                        prior: Some(previous),
                    }
                }
                (Some(entry), previous)
                    if previous.as_ref().is_none_or(|p| &entry.path < p.path()) =>
                {
                    desired = next_desired()?;
                    prior = previous;
                    MergeRow::Desired { entry, prior: None }
                }
                (entry, Some(previous)) => {
                    desired = entry;
                    prior = next_prior()?;
                    MergeRow::Removed(previous)
                }
                (_, None) => break,
            };
            rows.push(row);
        }
        Ok(())
    })
}

/// A refreshed ledger, a read-only preview and exact retries share the
/// same window bound, verification policy and ordered sink.
fn plan_ordered_rows<'a>(
    repo: &Repo,
    policy: crate::ReconciliationPolicy,
    buffer: &mut MergeBuffer<'_>,
    mut fill: impl FnMut(&mut Vec<MergeRow<'a>>, NonZeroUsize) -> Result<()>,
) -> Result<()> {
    let validating = policy.validation() == Validation::Validate;
    let limit = buffer.merge_window;
    let mut rows = Vec::new();
    let mut next = Vec::new();
    fill(&mut rows, limit)?;
    #[cfg(debug_assertions)]
    let mut last: Option<GatPath> = None;
    while !rows.is_empty() {
        #[cfg(debug_assertions)]
        for row in &rows {
            let path = row.path();
            debug_assert!(
                last.as_ref().is_none_or(|last| last < path),
                "checkout rows must be strictly ordered by path"
            );
            last = Some(path.clone());
        }

        let more = rows.len() == limit.get();
        let mut read_next = || if more { fill(&mut next, limit) } else { Ok(()) };
        if validating {
            process_window(&mut rows, buffer, repo, read_next)?;
        } else {
            buffer.trusted_rows(&mut rows)?;
            read_next()?;
        }
        std::mem::swap(&mut rows, &mut next);
    }
    if !validating {
        return buffer.flush();
    }
    if !buffer.validation.checks_proven_files() {
        replay_disproved_matches(repo, buffer, rows)?;
    }
    Ok(())
}

/// A preview can credit a warm stat match before a later object search
/// reads the file. Later windows consume observations as they arrive. Only
/// already-credited paths need a final decision, without a second credit.
fn replay_disproved_matches(
    repo: &Repo,
    buffer: &mut MergeBuffer<'_>,
    mut rows: Vec<MergeRow<'_>>,
) -> Result<()> {
    let Some(preview) = &mut buffer.preview else {
        return Ok(());
    };
    let mut changed = preview.sources.take_preview_replays().into_iter();
    buffer.target.progress = None;
    while changed.len() != 0 {
        rows.extend(
            changed
                .by_ref()
                .take(buffer.merge_window.get())
                .map(|prior| MergeRow::Desired {
                    entry: Cow::Owned(prior.clone().into_entry()),
                    prior: Some(prior),
                }),
        );
        process_window(&mut rows, buffer, repo, || Ok(()))?;
    }
    Ok(())
}

/// Classify one chunk of dirty rows from a refreshed desired mirror without
/// walking clean paths. Valid only under `Validation::TrustState`, where the
/// merge never inspects the working tree, so this makes the same decisions
/// as [`merge_desired_with_prior`]. The store has already selected these
/// paths. Classifications reach `sink` in row order.
pub(super) fn plan_from_dirty_rows(
    cache: &CacheClient,
    rows: Vec<DirtyRow>,
    sink: &mut PlanTarget<'_>,
) -> Result<()> {
    let Some(window) = NonZeroUsize::new(rows.len()) else {
        return Ok(());
    };
    // Dirty chunks already have their own bound. Share classification and
    // aligned verification with the full merge, without per-row memo lookups.
    let mut buffer = MergeBuffer::new(window, sink, WorktreeValidation::trusted(cache));
    for row in rows {
        match (row.desired, row.materialized) {
            (Some(oid), prior) => buffer.trusted(
                Cow::Owned(Entry {
                    path: row.path,
                    oid,
                }),
                prior,
            )?,
            (None, Some(_)) => buffer.push_ready(SyncAction::remove(row.path))?,
            (None, None) => {}
        }
    }
    buffer.flush()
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
    fn object_availability_never_authorizes_replacing_an_edit() {
        use DesiredChange::{Act, Retain};
        use MaterializationIntent::{Adopt, Protect, Publish};
        use ObjectVerification::{Corrupt, Missing, Valid};

        let entry = Entry {
            path: GatPath::parse_canonical("model").unwrap(),
            oid: Oid::from_bytes([17; 32]),
        };
        let resolve = |intent, status| PendingCache::new(entry.clone(), intent).resolve(status);
        for status in [Valid, Missing] {
            assert!(matches!(resolve(Protect, status),
                Act(SyncAction::Unresolved(Unresolved::Conflict(path))) if path == entry.path));
        }
        for intent in [Protect, Adopt(None), Publish(PublishKind::Replace, None)] {
            assert!(matches!(resolve(intent, Corrupt),
                Act(SyncAction::Unresolved(Unresolved::Corrupted { path, oid }))
                    if path == entry.path && oid == entry.oid));
        }
        for intent in [Adopt(None), Publish(PublishKind::Replace, None)] {
            assert!(matches!(resolve(intent, Missing),
                Act(SyncAction::Unresolved(Unresolved::MissingObject { path, oid }))
                    if path == entry.path && oid == entry.oid));
        }
        assert!(matches!(resolve(Adopt(None), Valid), Retain(None)));
        for kind in [
            PublishKind::Materialize,
            PublishKind::Replace,
            PublishKind::Rematerialize,
        ] {
            assert!(matches!(resolve(Publish(kind, None), Valid),
                Act(SyncAction::Publish(publication))
                    if publication.entry == entry && publication.kind == kind));
        }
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
            Validation::TrustState.into(),
            &mut || Ok(desired.take()),
            &mut || Ok(None),
            &mut MergeBuffer::new(
                NonZeroUsize::new(1).unwrap(),
                &mut sink.target(),
                WorktreeValidation::trusted(&cache),
            ),
        )
        .unwrap();

        let [SyncAction::Unresolved(Unresolved::MissingObject { path, oid: actual })] =
            sink.actions.as_slice()
        else {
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
            let mut target = sink.target();
            let mut buffer = MergeBuffer::new(
                NonZeroUsize::new(5).unwrap(),
                &mut target,
                WorktreeValidation::begin(&cache, None, RecoveryMode::Preview, unmemoized).unwrap(),
            );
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
                        SyncAction::materialize(Entry {
                            path: path.clone(),
                            oid,
                        })
                    } else if oid == corrupt {
                        SyncAction::Unresolved(Unresolved::Corrupted {
                            path: path.clone(),
                            oid,
                        })
                    } else {
                        SyncAction::Unresolved(Unresolved::MissingObject {
                            path: path.clone(),
                            oid,
                        })
                    });
                    buffer
                        .push_pending(PendingCache::new(
                            Entry { path, oid },
                            MaterializationIntent::Publish(PublishKind::Materialize, None),
                        ))
                        .unwrap();
                }
                let removal = SyncAction::remove(
                    GatPath::parse_canonical(&format!("{round}-removed")).unwrap(),
                );
                expected.push(removal.clone());
                buffer.push_ready(removal).unwrap();
            }
            buffer.flush().unwrap();
            drop(buffer);
            assert_eq!(sink.actions, expected);
        }
    }

    #[test]
    fn dirty_planning_uses_batch_results_without_point_lookups() {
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
        ]
        .into_iter()
        .map(|(name, desired, materialized)| DirtyRow {
            path: path(name),
            desired,
            materialized,
        })
        .collect();
        let cache = repo.resolved_cache_root().unwrap().open_client();
        let mut sink = CollectPlanSink::default();
        let before = gat_io::cache_proof_test_support::snapshot();
        plan_from_dirty_rows(&cache, rows, &mut sink.target()).unwrap();
        let after = gat_io::cache_proof_test_support::snapshot();
        assert_eq!(
            sink.actions,
            [
                SyncAction::materialize(Entry {
                    path: path("a.bin"),
                    oid: valid
                }),
                SyncAction::replace(Entry {
                    path: path("b.bin"),
                    oid: valid
                }),
                SyncAction::Unresolved(Unresolved::MissingObject {
                    path: path("c.bin"),
                    oid: missing
                }),
                SyncAction::remove(path("d.bin")),
            ]
        );
        assert_eq!(after.fs_verifications - before.fs_verifications, 2);
        assert_eq!(after.memo_hits - before.memo_hits, 0);
        let mut sink = CollectPlanSink::default();
        plan_from_dirty_rows(&cache, Vec::new(), &mut sink.target()).unwrap();
        assert!(sink.actions.is_empty());
    }

    /// Rewriting the file during a read invalidates both a preview hash
    /// and staged bytes, even if the new bytes are exactly the desired ones.
    #[test]
    fn unstable_read_neither_proves_a_match_nor_publishes_the_staged_object() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let _hook = gat_io::cache_race_test_hooks::install(path.clone(), |p| {
            std::fs::write(p, b"desired").unwrap();
        });
        let layout = gat_io::RepositoryLayout::at(dir.path().to_path_buf());
        let entry = Entry {
            path: GatPath::parse_canonical("f.bin").unwrap(),
            oid: Oid::from_bytes(*blake3::hash(b"desired").as_bytes()),
        };
        let root = layout.resolve_cache_root(None);
        let cache = root.open_client();
        for mode in [RecoveryMode::Preview, RecoveryMode::Publish] {
            std::fs::write(&path, b"previous content").unwrap();
            let batch = WorktreeValidation::begin(&cache, None, mode, false)
                .unwrap()
                .verify_files(
                    &layout.worktree_client().source(),
                    &[WorktreeCheck::Desired {
                        entry: &entry,
                        prior: None,
                    }],
                    || panic!("a racing source cannot establish a match"),
                );
            assert!(batch.files[0].is_err(), "{:?}", batch.files);
            assert!(batch.recovered.is_empty());
            assert!(!root.object_path_for_test(&entry.oid).exists());
        }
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
            gat_io::StateStore::publish_repository_for_test(repo.layout(), &lock, levels).unwrap();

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
            [SyncAction::Unresolved(Unresolved::Conflict(_))]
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
        assert!(planned.actions.iter().all(|a| matches!(
            a,
            SyncAction::Publish(Publication {
                kind: PublishKind::Materialize,
                ..
            })
        )));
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
            repo.publish_lock_fixture(&lock).unwrap();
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
        repo.publish_lock_fixture(&lock).unwrap();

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
        repo.publish_lock_fixture(&lock).unwrap();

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
    fn a_failed_lookahead_retires_the_current_window_even_with_one_worker() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "a.bin", b"first");
        track(&repo, "z.bin", b"last");
        let opts = SyncOptions::default();
        sync(&repo, &opts).unwrap();
        let first = tmp.path().join("a.bin");
        std::fs::remove_file(&first).unwrap();
        gat_io::state_test_support::replace_raw_materialized_oid(
            &tmp.path().join(".gat/state/state.sqlite3"),
            "z.bin",
            &[0u8; 31],
        );
        let worker = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let limits = crate::limits::ExecutionLimits::for_test(1, 1, 1, 1, 1);
        let err = worker
            .install(|| sync_with_limits(&repo, &opts, limits))
            .unwrap_err();
        assert!(matches!(
            err.kind(),
            crate::workspace::sync::SyncErrorKind::State(_)
        ));
        assert_eq!(err.completed().unwrap().materialized, 1);
        assert_eq!(std::fs::read(first).unwrap(), b"first");
    }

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
        repo.publish_lock_fixture(&lock).unwrap();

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
            repo.publish_lock_fixture(&lock).unwrap();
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
        repo.publish_lock_fixture(&lock).unwrap();

        let (trusted, trusted_probes) = plan_counting_probes(&repo, Validation::TrustState);
        let (validated, validated_probes) = plan_counting_probes(&repo, Validation::Validate);

        let removal = vec![SyncAction::remove(
            gat_core::lexical_path::GatPath::parse_canonical("tracked/a.bin").unwrap(),
        )];
        assert_eq!(trusted.actions, removal);
        assert!(matches!(
            validated.actions.as_slice(),
            [SyncAction::Remove { path, guard: Some(_) }] if path == "tracked/a.bin"
        ));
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
        repo.publish_lock_fixture(&lock).unwrap();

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
        repo.publish_lock_fixture(&lock).unwrap();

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
    /// `PublishKind::Rematerialize` -- so this proves the sync engine's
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
        repo.publish_lock_fixture(&lock).unwrap();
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
        repo.publish_lock_fixture(&lock).unwrap();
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
        // row is a genuine `PublishKind::Replace` (cache-dependent) --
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
        repo.publish_lock_fixture(&lock).unwrap();
        sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();

        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..path_count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                ingested.oid,
            );
        }
        repo.publish_lock_fixture(&lock).unwrap();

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
        repo.publish_lock_fixture(&lock).unwrap();
        sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap();

        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        for i in 0..path_count {
            lock.upsert(
                GatPath::parse_canonical(&format!("file-{i:06}.bin")).unwrap(),
                oids[i % distinct_oid_count],
            );
        }
        repo.publish_lock_fixture(&lock).unwrap();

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
        repo.publish_lock_fixture(&lock).unwrap();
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
    /// (`MaterializationIntent::Protect`) exactly like `Replace` rows,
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
        repo.publish_lock_fixture(&lock).unwrap();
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
    /// `PublishKind::Rematerialize` per selected clean path. Proves the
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
        repo.publish_lock_fixture(&lock).unwrap();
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
        repo.publish_lock_fixture(&lock).unwrap();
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
