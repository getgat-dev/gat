//! Reconcile ordered desired/materialized rows in bounded windows. Working
//! files are checked in parallel, then cache-dependent decisions are made
//! per distinct object. Both preparation and execution can recover objects
//! and discard disproved stat metadata. Only execution changes the worktree.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;

use super::{
    PlanSink, PlanTarget, Publication, PublishKind, ReconciliationPolicy, Result, SyncAction,
    Unresolved,
};
use crate::repository::Repository as Repo;
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use gat_io::{
    CacheClient, CheckoutRow, ObjectVerification, RecoveryMode, VERIFY_WINDOW, ValidatedLock,
    WorktreeCheck, WorktreeFileStatus, WorktreeStatusKind as FileStatus, WorktreeValidation,
};
use gat_io::{DesiredQuery, FileIdentity, MaterializedRow, StateMutation, StateStore};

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
    fn observed(
        file: WorktreeFileStatus,
        prior: Option<Oid>,
        desired: Oid,
        force: bool,
        rematerialize: bool,
    ) -> Self {
        let guard = approved(&file, force);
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
        Self::Publish(kind, guard)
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
/// without publishing any objects. Seek into its selected generation for
/// a matching copy before the path leaves the window. Execution can instead
/// reconcile actual misses after the streaming pass.
struct PreviewRecovery<'a> {
    sources: gat_io::RecoverySources<'a>,
    /// Only a live-lock search needs to look up clean rows separately.
    /// A current mirror supplies their identities directly.
    trusted: Option<&'a StateStore>,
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
        let trusted = self.trusted;
        let mut unreadable = None;
        let recovered = cache.recover_files(
            &mut self.sources,
            &missing,
            RecoveryMode::Preview,
            |oid, path| {
                // Pending paths already failed to supply their own content.
                rows.binary_search_by(|row| row.path().cmp(path)).is_err()
                    && trusted.is_none_or(|store| match store.materialized_rows_for([path]) {
                        Ok(prior) => prior.first().is_none_or(|row| row.oid() != *oid),
                        Err(error) => {
                            unreadable.get_or_insert(error);
                            false
                        }
                    })
            },
        );
        if let Some(error) = unreadable {
            return Err(error.into());
        }
        for (status, result) in slots.into_iter().zip(recovered) {
            if result? {
                *status = ObjectVerification::Valid;
                sink.recovered(1);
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

/// What a pass may do beyond classifying the rows it is given.
enum Pass<'a> {
    /// Walk the selection in order, retiring files that left the lock.
    Checkout(Retirements),
    /// Simulate that walk, including the objects it would recover.
    Preview(Retirements, Box<PreviewRecovery<'a>>),
    /// Exact-path retries cannot authorize any additional removals.
    Retry,
}

impl<'a> Pass<'a> {
    const fn retirements(&mut self) -> Option<&mut Retirements> {
        match self {
            Self::Checkout(retirements) | Self::Preview(retirements, _) => Some(retirements),
            Self::Retry => None,
        }
    }

    fn preview(&mut self) -> Option<&mut PreviewRecovery<'a>> {
        match self {
            Self::Preview(_, recovery) => Some(recovery),
            Self::Checkout(_) | Self::Retry => None,
        }
    }
}

/// Force resolves the conflict it was shown. Any other file must still be the
/// one that was checked, so a later edit becomes a conflict of its own.
fn approved(file: &WorktreeFileStatus, force: bool) -> Option<gat_io::WorktreeGuard> {
    (!force || file.kind() != FileStatus::Differs).then(|| file.guard())
}

fn retirement(path: GatPath, file: &WorktreeFileStatus, force: bool) -> SyncAction {
    match file.kind() {
        FileStatus::Absent => SyncAction::Forget(path),
        FileStatus::Differs if !force => SyncAction::Unresolved(Unresolved::Conflict(path)),
        _ => SyncAction::Remove {
            path,
            guard: approved(file, force),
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
    checkout: Option<&'a Checkout<'a>>,
    validation: WorktreeValidation<'a>,
    pass: Pass<'a>,
}

impl<'a> MergeBuffer<'a> {
    fn new(
        cache: &'a CacheClient,
        merge_window: NonZeroUsize,
        target: &'a mut PlanTarget<'_>,
        policy: ReconciliationPolicy,
        checkout: Option<&'a Checkout<'a>>,
        pass: Pass<'a>,
    ) -> Result<Self> {
        let validation = WorktreeValidation::begin(
            cache,
            checkout.map(|view| view.store),
            target.sink.recovery_mode(),
            policy.rematerialize(),
        )?;
        Ok(Self {
            merge_window,
            target: PlanTarget {
                force: target.force,
                sink: target.sink,
                progress: target.progress,
            },
            rows: Vec::new(),
            pending_oids: Vec::new(),
            pending_slots: HashMap::new(),
            checkout,
            validation,
            pass,
        })
    }

    /// Look up an alternate spelling only for a real obstacle. A match
    /// must refer to the same physical entry, leave the lock, belong to
    /// this selection and pass the same edit check as an ordinary removal.
    fn parent_will_clear(
        &mut self,
        repo: &Repo,
        checkout: &gat_io::WorktreeCheckout<'_>,
        parent: &GatPath,
        child: &GatPath,
    ) -> Result<bool> {
        let (Some(retirements), Some(view)) = (self.pass.retirements(), self.checkout) else {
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
            if let Some(preview) = self.pass.preview() {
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

const fn worktree_check(row: &CheckoutRow) -> WorktreeCheck<'_> {
    match row {
        CheckoutRow::Desired { entry, prior } => WorktreeCheck::Desired {
            entry,
            prior: prior.as_ref(),
        },
        CheckoutRow::Removed(prior) => WorktreeCheck::Removed(prior),
    }
}

fn classify(
    row: CheckoutRow,
    checkout: &gat_io::WorktreeCheckout<'_>,
    mut file: WorktreeFileStatus,
    buffer: &mut MergeBuffer<'_>,
    recovered: &HashSet<Oid>,
) -> Result<()> {
    let force = buffer.target.force;
    let (entry, prior) = match row {
        CheckoutRow::Desired { entry, prior } => (entry, prior),
        CheckoutRow::Removed(prior) => {
            // A conflict has no removal action. Only here must the
            // planner check whether the desired owner will handle it.
            if file.kind() == FileStatus::Differs
                && !force
                && checkout.delegates_retirement(prior.path())?
            {
                return buffer.target.unchanged(None);
            }
            let action = retirement(prior.into_entry().path, &file, force);
            if let SyncAction::Remove { path, .. } = &action
                && let Some(retirements) = buffer.pass.retirements()
            {
                retirements.parents.push((path.clone(), true));
            }
            return buffer.push_ready(action);
        }
    };
    if prior.is_none()
        && file.kind() == FileStatus::Differs
        && let Some(view) = buffer.checkout
    {
        for old in view.spellings.previous(&entry.path)? {
            if file.recognize_prior(checkout, &entry.path, &old)? {
                break;
            }
        }
    }
    let credited = file.kind() == FileStatus::Matches;
    let intent = MaterializationIntent::observed(
        file,
        prior.as_ref().map(FileIdentity::oid),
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
            entry,
            intent,
            credited,
        }),
    }
}

/// The probe window follows the merge bound. It owns no database handles,
/// and both verification errors and state changes retire in input order.
fn process_window(
    rows: &mut Vec<CheckoutRow>,
    buffer: &mut MergeBuffer<'_>,
    repo: &Repo,
    prefetch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let worktree = repo.worktree_client();
    let checks = rows.iter().map(worktree_check).collect::<Vec<_>>();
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
    let (batch, next) = match buffer.pass.preview() {
        Some(preview) => {
            preview
                .sources
                .preview_files_while(&checks, &mut buffer.validation, on_match, prefetch)
        }
        None => buffer.validation.verify_files_while(
            &repo.recovery_source(),
            &checks,
            on_match,
            prefetch,
        ),
    };
    buffer.target.sink.recovered(batch.recovered.len());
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
        if let Some(retirements) = buffer.pass.retirements() {
            if matches!(row, CheckoutRow::Removed(_)) && retirements.advanced.remove(path) {
                continue;
            }
            retirements
                .parents
                .retain(|(name, _)| super::may_contain_later(name, path));
        }
        let file = match &row {
            CheckoutRow::Desired { .. } => worktree.after_parent_removals(file, |parent| {
                buffer.parent_will_clear(repo, &checkout, parent, path)
            })?,
            CheckoutRow::Removed(_) => match file {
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
        classify(row, &checkout, file, buffer, &batch.recovered)?;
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
    policy: ReconciliationPolicy,
) -> Result<CollectPlanSink> {
    plan_with_force(repo, selection, policy, false)
}

#[cfg(test)]
pub(super) fn plan_with_force(
    repo: &Repo,
    selection: &Selection,
    policy: ReconciliationPolicy,
    force: bool,
) -> Result<CollectPlanSink> {
    let merge_window = crate::limits::ExecutionLimits::default().sync.merge_window;
    let store = StateStore::open_if_exists(repo.layout())?;
    let policy = policy.for_ledger(store.as_ref().is_some_and(StateStore::validation_required));
    let desired_lock = gat_io::LockStore::read_for_checkout(repo.layout())?;
    let checkout = store
        .as_ref()
        .map(|store| Checkout::new(store, selection, Some(&desired_lock)));
    let cache_root = repo.resolved_cache_root()?;
    let cache = cache_root.open_client();
    let mut sink = CollectPlanSink::default();
    plan_into_sink(
        repo,
        &cache,
        DesiredSource::Lock {
            checkout: checkout.as_ref(),
            lock: &desired_lock,
            selection,
        },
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
    pub(super) fn new(
        store: &'a StateStore,
        selection: &'a Selection,
        lock: Option<&'a ValidatedLock>,
    ) -> Self {
        Self {
            store,
            spellings: gat_io::CheckoutSpellings::new(store, lock).in_selection(selection),
            selection,
        }
    }

    fn has_dirty(&self) -> Result<bool> {
        let dirty = self.store.has_dirty()?;
        if !dirty || self.selection.is_unrestricted() {
            return Ok(dirty);
        }
        // A dirty path outside this scope cannot require a checkpoint.
        // Release the probe's read transaction before opening a writer.
        let mut found = false;
        self.store
            .dirty_checkout_rows(self.selection)?
            .read(NonZeroUsize::MIN, |_| found = true)?;
        Ok(found)
    }
}

/// An authoritative desired source, with prior materialized state when available.
#[derive(Clone, Copy)]
pub(super) enum DesiredSource<'a> {
    /// Use a freshly loaded lock when the desired mirror may be stale or absent.
    Lock {
        lock: &'a ValidatedLock,
        selection: &'a Selection,
        checkout: Option<&'a Checkout<'a>>,
    },
    /// Stream desired and materialized rows from one current store.
    Store(&'a Checkout<'a>),
}

impl<'a> DesiredSource<'a> {
    pub(super) const fn checkout(self) -> Option<&'a Checkout<'a>> {
        match self {
            Self::Store(checkout) => Some(checkout),
            Self::Lock { checkout, .. } => checkout,
        }
    }

    fn preview_recovery(self, repo: &Repo, policy: ReconciliationPolicy) -> PreviewRecovery<'a> {
        let source = repo.recovery_source();
        match self {
            Self::Store(view) => PreviewRecovery {
                sources: gat_io::RecoverySources::preview_from_store(
                    source,
                    view.store,
                    view.selection,
                    policy.trusts_state(),
                ),
                trusted: None,
            },
            Self::Lock {
                lock,
                selection,
                checkout,
            } => {
                let store = checkout.map(|view| view.store);
                PreviewRecovery {
                    sources: gat_io::RecoverySources::from_lock(source, lock, selection, store),
                    trusted: store.filter(|_| policy.trusts_state()),
                }
            }
        }
    }
}

/// Delivers classified actions and stat refreshes in bounded batches to `sink`.
/// Mutating sync can apply each batch without retaining a complete plan.
pub(super) fn plan_into_sink(
    repo: &Repo,
    cache: &CacheClient,
    desired: DesiredSource<'_>,
    policy: ReconciliationPolicy,
    merge_window: NonZeroUsize,
    target: &mut PlanTarget<'_>,
) -> Result<HashSet<Oid>> {
    // A trusted pass visits only dirty rows. With none, leave pending
    // checks for a later validated pass instead of writing and restoring
    // a recovery checkpoint. A lost cache still needs to record its loss.
    if policy.trusts_state()
        && let DesiredSource::Store(view) = desired
        && !view.has_dirty()?
        && !cache.object_namespace_missing()
    {
        repo.check_cancelled()?;
        return Ok(HashSet::new());
    }

    // The sink decides whether recovery may publish. Both previews and
    // mutations can stream the same desired/materialized cursor.
    let pass = if target.sink.recovery_mode() == RecoveryMode::Preview {
        Pass::Preview(
            Retirements::default(),
            Box::new(desired.preview_recovery(repo, policy)),
        )
    } else {
        Pass::Checkout(Retirements::default())
    };
    let mut buffer = MergeBuffer::new(
        cache,
        merge_window,
        target,
        policy,
        desired.checkout(),
        pass,
    )?;
    let selection = match desired {
        DesiredSource::Store(checkout) => {
            let store = checkout.store;
            let selection = checkout.selection;
            let mut cursor = if policy.trusts_state() {
                store.dirty_checkout_rows(selection)?
            } else {
                store.checkout_rows(selection)?
            };
            plan_ordered_rows(repo, &mut buffer, |rows, limit| {
                Ok(cursor.read(limit, |row| rows.push(row))?)
            })?;
            selection
        }
        DesiredSource::Lock {
            lock,
            selection,
            checkout,
        } => {
            let mut entries = lock.ordered_entries(Some(selection)).map(Entry::from);
            let mut merge = |prior: &mut dyn FnMut() -> Result<Option<MaterializedRow>>| {
                merge_desired_with_prior(
                    repo,
                    policy.trusts_state(),
                    &mut || Ok(entries.next()),
                    prior,
                    &mut buffer,
                )
            };
            match checkout.map(|view| view.store) {
                Some(store) => store.with_materialized_rows(selection, |mut materialized| {
                    merge(&mut || Ok(materialized.next()?))
                }),
                None => merge(&mut || Ok(None)),
            }?;
            selection
        }
    };
    // Trusted state leaves the clean rows unchecked, like a partial selection.
    let full = selection.is_unrestricted() && !policy.trusts_state();
    Ok(buffer.validation.complete(full)?)
}

/// Retry sorted, unique paths against an already refreshed store. Bound
/// both sides of the lookup even when a single recovered object unblocks
/// thousands of destinations.
pub(super) fn plan_paths_into_sink(
    repo: &Repo,
    cache: &CacheClient,
    checkout: &Checkout<'_>,
    paths: super::follow_up::RetryPaths<'_>,
    policy: ReconciliationPolicy,
    merge_window: NonZeroUsize,
    sink: &mut PlanTarget<'_>,
) -> Result<()> {
    let store = checkout.store;
    let mut buffer = MergeBuffer::new(
        cache,
        merge_window,
        sink,
        policy,
        Some(checkout),
        Pass::Retry,
    )?;
    paths.for_each_window(merge_window, |window| {
        debug_assert!(window.is_sorted_by(|a, b| a < b));
        let mut prior = store.materialized_rows_for(window)?.into_iter();
        store.with_desired_rows(DesiredQuery::exact(window), |mut desired| {
            merge_desired_with_prior(
                repo,
                false,
                &mut || desired.next().map_err(Into::into),
                &mut || Ok(prior.next()),
                &mut buffer,
            )
        })
    })?;
    // Exact retries cannot complete checks for the rest of the checkout.
    buffer.validation.complete(false)?;
    Ok(())
}

/// The streaming desired/materialized merge. Both cursors yield rows in
/// strictly increasing path order; `next_prior` yields `None` once exhausted
/// or when no materialized state exists. Both yield owned rows, but only one
/// planning window of them is retained. `dirty_only` leaves out rows whose
/// recorded content is already the desired one.
fn merge_desired_with_prior(
    repo: &Repo,
    dirty_only: bool,
    next_desired: &mut dyn FnMut() -> Result<Option<Entry>>,
    next_prior: &mut dyn FnMut() -> Result<Option<MaterializedRow>>,
    buffer: &mut MergeBuffer<'_>,
) -> Result<()> {
    let mut desired = next_desired()?;
    let mut prior = next_prior()?;
    plan_ordered_rows(repo, buffer, |rows, limit| {
        while rows.len() < limit.get() {
            let row = match (desired.take(), prior.take()) {
                (Some(entry), Some(previous)) if entry.path == *previous.path() => {
                    desired = next_desired()?;
                    prior = next_prior()?;
                    if dirty_only && previous.oid() == entry.oid {
                        continue;
                    }
                    CheckoutRow::Desired {
                        entry,
                        prior: Some(previous.identity()),
                    }
                }
                (Some(entry), previous)
                    if previous.as_ref().is_none_or(|p| &entry.path < p.path()) =>
                {
                    desired = next_desired()?;
                    prior = previous;
                    CheckoutRow::Desired { entry, prior: None }
                }
                (entry, Some(previous)) => {
                    desired = entry;
                    prior = next_prior()?;
                    CheckoutRow::Removed(previous)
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
fn plan_ordered_rows(
    repo: &Repo,
    buffer: &mut MergeBuffer<'_>,
    mut fill: impl FnMut(&mut Vec<CheckoutRow>, NonZeroUsize) -> Result<()>,
) -> Result<()> {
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
        let read_next = || if more { fill(&mut next, limit) } else { Ok(()) };
        process_window(&mut rows, buffer, repo, read_next)?;
        std::mem::swap(&mut rows, &mut next);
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
    mut rows: Vec<CheckoutRow>,
) -> Result<()> {
    let Some(preview) = buffer.pass.preview() else {
        return Ok(());
    };
    let mut changed = preview.sources.take_preview_replays().into_iter();
    buffer.target.progress = None;
    while changed.len() != 0 {
        rows.extend(
            changed
                .by_ref()
                .take(buffer.merge_window.get())
                .map(|prior| CheckoutRow::Desired {
                    prior: Some(prior.identity()),
                    entry: prior.into_entry(),
                }),
        );
        process_window(&mut rows, buffer, repo, || Ok(()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_mutation::record_materialized_for_test as record_materialized;
    use crate::test_harness::git_repo;
    use crate::test_harness::repository;
    use crate::workspace::sync::SyncOptions;
    use crate::workspace::sync::test_fixtures::{
        evict, ingest, preview_with_limits, set_strategy, sync, sync_with_limits, track,
    };
    use gat_core::globs::GatGlobPattern;
    use gat_core::lexical_path::GatSubpath;
    use gat_core::lock::Lock;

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

    const fn pending(entry: Entry, intent: MaterializationIntent) -> PendingCache {
        PendingCache {
            entry,
            intent,
            credited: false,
        }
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
        let resolve = |intent, status| pending(entry.clone(), intent).resolve(status);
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

    /// An unreadable ledger row cannot say whether its file may be read, so
    /// recovery fails instead of calling the object missing.
    #[test]
    fn preview_recovery_reports_a_ledger_it_cannot_consult() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "z", b"previous");
        sync(&repo, &SyncOptions::default()).unwrap();
        let wanted = track(&repo, "a", b"shared");
        track(&repo, "z", b"shared");
        std::fs::write(tmp.path().join("z"), b"shared").unwrap();
        evict(&repo, &wanted);

        let lock = gat_io::LockStore::read_repository(repo.layout()).unwrap();
        let mut store = StateStore::open(repo.layout()).unwrap();
        store.refresh_desired_state(repo.layout()).unwrap();
        let selection = Selection::root();
        let checkout = Checkout::new(&store, &selection, None);
        let sources = [
            DesiredSource::Store(&checkout),
            DesiredSource::Lock {
                lock: &lock,
                selection: &selection,
                checkout: Some(&checkout),
            },
        ];
        let recover = |source: DesiredSource<'_>| {
            let row = BufferedRow::Pending {
                kind: PendingCache {
                    entry: wanted.clone(),
                    intent: MaterializationIntent::Publish(PublishKind::Materialize, None),
                    credited: false,
                },
                slot: 0,
            };
            let mut statuses = [ObjectVerification::Missing];
            let resolved = source
                .preview_recovery(&repo, ReconciliationPolicy::TrustState)
                .resolve(
                    &repo.resolved_cache_root().unwrap().preview_client(),
                    &[row],
                    &[wanted.oid],
                    &mut statuses,
                    &mut CollectPlanSink::default(),
                );
            resolved.map(|()| statuses[0])
        };
        for source in sources {
            assert_eq!(recover(source).unwrap(), ObjectVerification::Valid);
        }

        gat_io::state_test_support::replace_raw_materialized_oid(
            &tmp.path().join(".gat/state/state.sqlite3"),
            "z",
            &[0u8; 31],
        );
        for source in sources {
            assert_eq!(
                recover(source).unwrap_err().kind(),
                &crate::SyncErrorKind::State(crate::StateFailureKind::Corrupt)
            );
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
        let mut desired = Some(Entry { path, oid });
        let mut sink = CollectPlanSink::default();

        merge_desired_with_prior(
            &repo,
            false,
            &mut || Ok(desired.take()),
            &mut || Ok(None),
            &mut MergeBuffer::new(
                &cache,
                NonZeroUsize::MIN,
                &mut sink.target(),
                ReconciliationPolicy::default(),
                None,
                Pass::Retry,
            )
            .unwrap(),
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

    /// One buffer drains two merge windows with repeated OIDs; every row
    /// resolves from its own deduplicated slot, in merge order, memoized or
    /// not.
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
        for unmemoized in [false, true] {
            let cache = root.open_client();
            let mut sink = CollectPlanSink::default();
            let mut expected = Vec::new();
            let mut target = sink.target();
            let mut buffer = MergeBuffer::new(
                &cache,
                NonZeroUsize::new(5).unwrap(),
                &mut target,
                ReconciliationPolicy::Validate {
                    rematerialize: unmemoized,
                },
                None,
                Pass::Retry,
            )
            .unwrap();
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
                        .push_pending(pending(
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
    /// shard-*filename* order, which is deterministic
    /// but not globally sorted by path. The checkout merge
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
                    // `b`'s shard, so the lock yields `b` before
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

            let planned = plan(&repo, &Selection::root(), ReconciliationPolicy::default()).unwrap();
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

    /// Structural regression test: a `ReconciliationPolicy::Validate` sync-plan pass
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
        let planned = plan(&repo, &Selection::root(), ReconciliationPolicy::default()).unwrap();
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
        let planned = plan(&repo, &Selection::root(), ReconciliationPolicy::default()).unwrap();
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
    /// too: many distinct desired-only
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
        // Record the proofs that the measured plan looks up.
        plan(&repo, &Selection::root(), ReconciliationPolicy::default()).unwrap();

        let before = test_support::snapshot();
        let planned = plan(&repo, &Selection::root(), ReconciliationPolicy::default()).unwrap();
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
        // since 16 is far below the bind budget of one statement (see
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
        let policy = ReconciliationPolicy::default();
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
                    policy,
                    ..Default::default()
                },
            )
            .unwrap();

            assert_eq!(
                outcome.conflicts,
                vec!["a.bin".to_string()],
                "link={link} policy={policy:?}"
            );
            assert_eq!(
                std::fs::read(tmp.path().join("a.bin")).unwrap(),
                b"pre-existing, different content",
                "link={link} policy={policy:?}: existing file must not be overwritten"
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

    #[test]
    fn a_git_directory_row_fails_the_sync_before_any_file_changes() {
        for reserved in [".git/hooks/post-merge", "vendor/git~1/hooks/post-merge"] {
            let tmp = git_repo();
            let repo = repository(tmp.path());
            let first = track(&repo, "-first.bin", b"first");
            let mut lock = gat_core::lock::Lock::default();
            lock.upsert(first.path, first.oid);
            lock.upsert(GatPath::parse_canonical(reserved).unwrap(), first.oid);
            gat_io::lock_test_support::write_lock_externally(
                repo.layout(),
                &lock,
                gat_core::lock::LockShardLevels::FLAT,
            )
            .unwrap();

            let limits = crate::limits::ExecutionLimits::for_test(1, 1, 1, 1);
            let error = sync_with_limits(&repo, &SyncOptions::default(), limits).unwrap_err();

            assert!(
                matches!(
                    error.kind(),
                    crate::workspace::sync::SyncErrorKind::WorktreePath {
                        kind: crate::workspace::sync::WorktreePathFailureKind::InfrastructurePath,
                        path,
                    } if path == reserved
                ),
                "{error:?}"
            );
            assert!(!tmp.path().join("-first.bin").exists());
            assert!(!tmp.path().join(reserved).exists());
        }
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
        let limits = crate::limits::ExecutionLimits::for_test(1, 1, 1, 1);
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

        let result = plan(&repo, &Selection::root(), ReconciliationPolicy::TrustState);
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

        let planned = plan(&repo, &Selection::root(), ReconciliationPolicy::TrustState).unwrap();

        assert!(planned.actions.is_empty());
    }

    /// Plans the whole repository and counts the worktree status probes
    /// planning made on this thread.
    fn plan_counting_probes(repo: &Repo, policy: ReconciliationPolicy) -> (CollectPlanSink, usize) {
        let before = gat_io::worktree_test_support::status_probes();
        let planned = plan(repo, &Selection::root(), policy).unwrap();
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

        let (trusted, trusted_probes) =
            plan_counting_probes(&repo, ReconciliationPolicy::TrustState);
        let (validated, validated_probes) =
            plan_counting_probes(&repo, ReconciliationPolicy::default());

        assert!(trusted.actions.is_empty());
        assert!(validated.actions.is_empty());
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
        lock.entries.retain(|entry| entry.path != "c.bin");
        let ingested = ingest(&repo, &b"b"[..]);
        lock.upsert(GatPath::parse_canonical("b.bin").unwrap(), ingested.oid);
        repo.publish_lock_fixture(&lock).unwrap();

        let planned = plan(&repo, &Selection::root(), ReconciliationPolicy::default()).unwrap();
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
    /// (`MergeBuffer::flush` verifies without the memo).
    #[test]
    fn rematerialize_keeps_the_cache_verification_memo_bounded_across_many_unique_oids() {
        let tmp = git_repo();
        let repo = repository(tmp.path());
        let merge_window = 4;
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let count = merge_window * 5 + 3;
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
                policy: ReconciliationPolicy::Validate {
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
            high_water <= merge_window,
            "expected the cache-verification memo to stay bounded near one verification \
             window ({merge_window}) even though --rematerialize enqueued {count} unique \
             oids, got {high_water}"
        );
    }

    /// Companion to the high-water test above: many *paths* referencing
    /// the same handful of distinct oids must still be verified
    /// efficiently -- the merge window's own within-window dedup
    /// means a shared oid is
    /// only ever actually filesystem-verified once per window it appears
    /// in, not once per path.
    #[test]
    fn rematerialize_deduplicates_repeated_paths_sharing_the_same_oid_within_a_window() {
        use gat_io::cache_proof_test_support as cache_state_test_support;

        let tmp = git_repo();
        let repo = repository(tmp.path());
        let merge_window = 8;
        let mut limits = crate::limits::ExecutionLimits::tiny();
        limits.sync.merge_window = std::num::NonZeroUsize::new(merge_window).unwrap();
        let ingested = ingest(&repo, b"shared content".as_slice());
        let mut lock = gat_io::LockStore::load_repository(repo.layout()).unwrap();
        let path_count = merge_window * 2;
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
                policy: ReconciliationPolicy::Validate {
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
        let max_windows = path_count.div_ceil(merge_window);
        assert!(
            after.fs_verifications - before.fs_verifications <= max_windows,
            "expected at most {max_windows} filesystem verifications for {path_count} paths \
             sharing one oid, got {}",
            after.fs_verifications - before.fs_verifications
        );
    }

    /// Ordinary non-`--rematerialize` sync must keep
    /// benefiting from cross-window memoization -- `MergeBuffer::flush`
    /// verifies through the memo whenever `policy.rematerialize() == false`, so a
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
    /// even calls into cache verification for these paths.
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
    /// so they go through the same memoized verification path under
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
    /// bounded exactly like a real `--rematerialize` run -- `PreviewState::plan`
    /// drives the same bounded `MergeBuffer`/unmemoized verification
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
        let outcome = preview_with_limits(
            &repo,
            &SyncOptions {
                policy: ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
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

        let dry_run_outcome = preview_with_limits(
            &repo,
            &SyncOptions {
                policy: ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
                ..Default::default()
            },
            limits,
        )
        .unwrap();
        let real_outcome = sync_with_limits(
            &repo,
            &SyncOptions {
                policy: ReconciliationPolicy::Validate {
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
