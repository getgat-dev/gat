//! Try the selected working file first, then seek alternatives only for
//! unresolved objects. The coordinator owns the pinned desired view.
//! Workers try independent objects in parallel, one source at a time per object.

use super::WorktreeProofs;
use super::verification::{Stage, WorktreeValidation};
use super::{
    Access, Ancestry, EntryKind, FileIdentity, RecoveryMode, WorktreeBatch, WorktreeCheck,
    WorktreeClient, check_ancestors, entry_kind, resolve_worktree_path,
};
use crate::ValidatedLock;
use crate::cache::object::LocalPublication;
use crate::cache::{CacheClient, CachePublication, CacheWriter, ObjectVerification, VERIFY_WINDOW};
use crate::file_state::CoherentObservation;
use crate::state::ReplacementTargets;
use crate::{CacheResult, DesiredWalk, MaterializedRow, StateStore, StateStoreError};
use gat_core::lexical_path::GatPath;
use gat_core::lock::EntryRef;
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use rayon::prelude::*;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// Shorter than a verification window so proof lookup can overlap file I/O.
const PRIOR_BATCH: usize = 512;

impl WorktreeClient<'_> {
    #[must_use]
    pub fn source(self) -> WorktreeSource {
        WorktreeSource {
            root: self.root.into(),
            cancelled: None,
        }
    }
}

/// A candidate source is useful only after cache verification reports a
/// miss. This owned capability can travel to a transfer worker.
#[derive(Clone)]
pub struct WorktreeSource {
    pub(super) root: Arc<Path>,
    cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl WorktreeSource {
    /// Stop admitting sources and discard uncommitted staging on interruption.
    /// The transfer coordinator owns the final cancellation outcome.
    #[must_use]
    pub fn with_cancellation(
        mut self,
        cancelled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.cancelled = Some(Arc::new(cancelled));
        self
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.as_ref().is_some_and(|check| check())
    }

    /// There is no missing ancestor to seek past when files live directly
    /// under the root. Only the reserved repository entries may be ignored.
    fn empty_checkout(&self) -> bool {
        std::fs::read_dir(&self.root).is_ok_and(|mut entries| {
            entries.all(|item| {
                item.is_ok_and(|entry| {
                    let name = entry.file_name();
                    crate::repository_layout::RESERVED_ROOT_NAMES
                        .iter()
                        .any(|reserved| name == *reserved)
                })
            })
        })
    }

    /// Share a directory check only across siblings within a single
    /// probe. An existing leaf, obstruction or error defers to the normal
    /// reader, which checks the full ancestry before opening any file.
    fn absence_probe(&self) -> impl FnMut(&GatPath) -> Option<DesiredWalk> + '_ {
        let mut occupied = None;
        move |path| {
            let full = resolve_worktree_path(&self.root, path).ok()?;
            let parent = full.parent()?;
            if occupied.as_deref() == Some(parent) {
                return (entry_kind(&full, path).ok()? == EntryKind::Missing)
                    .then_some(DesiredWalk::Next);
            }
            let ancestry = check_ancestors(&self.root, path, Access::Read).ok()?;
            let directory = match &ancestry {
                Ancestry::Missing(parent) => parent.as_path(),
                Ancestry::Directories if entry_kind(&full, path).ok()? == EntryKind::Missing => {
                    if parent == self.root.as_ref()
                        || std::fs::read_dir(parent).ok()?.next().is_some()
                    {
                        occupied = Some(parent.to_owned());
                        return Some(DesiredWalk::Next);
                    }
                    parent
                }
                Ancestry::Directories | Ancestry::Obstructed(_) => return None,
            };
            let relative = directory.strip_prefix(&self.root).ok()?;
            Some(DesiredWalk::SkipBelow(GatPath::normalize(relative).ok()?))
        }
    }
}

enum Index<'a> {
    Store(crate::state::CopyQuery<'a>),
    // Cache repair already grouped the lock by object. The ledger may
    // disprove a shortcut, but must never exclude a repair source.
    Repair {
        groups: &'a [&'a [EntryRef<'a>]],
        prior: Option<&'a StateStore>,
    },
    // A preview cannot refresh a stale mirror. Sort borrowed references
    // lazily, only when an object really needs another source.
    Lock {
        lock: &'a ValidatedLock,
        selection: &'a Selection,
        prior: Option<&'a StateStore>,
        sorted: OnceCell<Vec<EntryRef<'a>>>,
    },
}

/// A cache publication can outlive its checkout. Remember the affected
/// IDs before publishing, without writing for a clean selected generation.
#[derive(Default)]
pub(crate) struct ReplacementCheckpoint {
    required: OnceCell<bool>,
    recorded: RefCell<ReplacementTargets>,
}

impl ReplacementCheckpoint {
    pub(crate) fn required(
        &self,
        probe: impl FnOnce() -> Result<bool, StateStoreError>,
    ) -> Result<bool, StateStoreError> {
        if let Some(&required) = self.required.get() {
            return Ok(required);
        }
        let required = probe()?;
        Ok(*self.required.get_or_init(|| required))
    }

    pub(crate) fn protect(
        &self,
        root: &Path,
        objects: impl Iterator<Item = Oid>,
    ) -> CacheResult<()> {
        // Retrying a page of the same search needs no further writes.
        // Leave the in-memory set unchanged if the write fails.
        let mut targets = self.recorded.borrow().clone();
        for oid in objects {
            targets.insert(&oid);
        }
        if *self.recorded.borrow() == targets {
            return Ok(());
        }
        let layout = crate::RepositoryLayout::at(root.to_path_buf());
        let _guard = crate::RepoLock::acquire_repository(&layout)?;
        // A separate writer keeps the selected read snapshot pinned.
        StateStore::open(&layout)
            .and_then(|store| {
                let pending = store.pending_recovery().with_replacements(targets.clone());
                store.set_pending_recovery(pending)
            })
            .map_err(|error| crate::CacheError::WorktreeState(Box::new(error)))?;
        self.recorded.replace(targets);
        Ok(())
    }
}

/// A selected view of a single desired generation. Additional eligibility
/// rules (notably push ownership) also apply to every alternate path.
pub struct RecoverySources<'a> {
    source: WorktreeSource,
    index: Index<'a>,
    disproved: DisprovedStats,
    retired_proofs: bool,
    replacements: ReplacementCheckpoint,
    eligible: Box<dyn FnMut(&GatPath) -> bool + 'a>,
    // Only keep observations when a later validation will consume them.
    // Preview observations never leave this selection.
    observations: Option<WorktreeProofs>,
    // Simulated publications and exhausted searches. These never become
    // durable proofs or escape into a mutating checkout.
    preview: HashMap<Oid, ObjectVerification>,
}

struct Candidate {
    path: GatPath,
    prior: Option<FileIdentity>,
    observation: Option<CoherentObservation<Oid>>,
}

pub(crate) struct RecoveredFile {
    pub(crate) size: u64,
    pub(crate) publication: Option<CachePublication>,
}

/// A coordinator fills a bounded page for each unresolved object. A page
/// owns every path and proof it needs, so it can also run on a transfer
/// worker while the coordinator drives independent network operations.
pub(crate) struct RecoveryBatch {
    reader: RecoveryReader,
    pending: Vec<Search>,
    started: bool,
}

pub(crate) struct RecoveryFailure {
    slot: usize,
    pub(crate) oid: Oid,
    pub(crate) source: crate::CacheError,
}

/// A batch can fail after reading an edit. Keep refutations independent of
/// successful publications and checkout reuse. Only a contradiction locks
/// the queue, and only the coordinator opens a ledger writer.
#[derive(Clone, Default)]
pub(crate) struct DisprovedStats(Arc<Mutex<Vec<MaterializedRow>>>);

impl DisprovedStats {
    fn pending(&self) -> std::sync::MutexGuard<'_, Vec<MaterializedRow>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn record(
        &self,
        prior: Option<FileIdentity>,
        path: &GatPath,
        actual: Oid,
        stat: crate::file_state::StatProof,
    ) -> bool {
        let Some(row) = prior.and_then(|identity| identity.disproved_by(path, actual, stat)) else {
            return false;
        };
        self.pending().push(row);
        true
    }

    fn take(&self) -> Vec<MaterializedRow> {
        std::mem::take(&mut *self.pending())
    }

    /// The caller holds the repository lock. Only a refuted proof needs
    /// a writer alongside the pinned selection.
    pub(super) fn commit(
        layout: &crate::RepositoryLayout,
        rows: &[MaterializedRow],
    ) -> Result<(), StateStoreError> {
        StateStore::open(layout)?.invalidate_proofs(rows)
    }

    /// An independent WAL writer can retire the exact observed tuples
    /// without disturbing the pinned selection. Never hold the queue lock
    /// across filesystem or database work.
    pub(crate) fn retire(&self, layout: &crate::RepositoryLayout) -> CacheResult<bool> {
        self.retire_with(layout, || Ok(crate::RepoLock::acquire_repository(layout)?))
    }

    fn retire_with<G>(
        &self,
        layout: &crate::RepositoryLayout,
        acquire: impl FnOnce() -> CacheResult<G>,
    ) -> CacheResult<bool> {
        let rows = self.take();
        if rows.is_empty() {
            return Ok(false);
        }
        let retire = || -> CacheResult<()> {
            let _lock = acquire()?;
            Self::commit(layout, &rows)
                .map_err(|error| crate::CacheError::WorktreeState(Box::new(error)))
        };
        if let Err(error) = retire() {
            // Other tickets can have supplied some of this batch. Neither
            // their retries nor final cancellation cleanup may lose it.
            self.pending().extend(rows);
            return Err(error);
        }
        Ok(true)
    }
}

struct RecoveryReader {
    source: WorktreeSource,
    disproved: DisprovedStats,
    scope: RecoveryScope,
    remember: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryScope {
    Preview,
    /// Checkout already holds the repository mutation lock.
    Checkout,
    Transfer,
    /// The lock is authoritative, even if the ledger disagrees.
    Repair,
}

impl RecoveryScope {
    /// A transfer can skip a known older version. A checkout (including
    /// preview lookahead) must check those bytes before replacing it.
    /// The repair lock is authoritative even with an out-of-date ledger.
    fn source_identity(self, candidate: &Candidate, target: Oid) -> Option<FileIdentity> {
        match self {
            Self::Transfer => candidate.prior,
            Self::Checkout | Self::Preview => candidate.prior.filter(|prior| prior.oid == target),
            Self::Repair => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Continuation {
    Done,
    NextPage,
    /// Commit the refutation before trying another copy or the remote.
    RetireProofs,
}

struct Search {
    slot: usize,
    oid: Oid,
    stage: Stage,
    candidates: Vec<Candidate>,
    preferred: Option<GatPath>,
    after: Option<GatPath>,
    continuation: Continuation,
    #[cfg(any(test, feature = "test-support"))]
    checked: usize,
}

type SearchResult = (usize, CacheResult<Option<RecoveredFile>>);

impl Search {
    /// A final miss is observable only when the last page is exhausted.
    fn advance(
        &mut self,
        reader: &RecoveryReader,
        writer: Option<&CacheWriter>,
    ) -> Option<SearchResult> {
        let result = self.try_page(reader, writer);
        if self.continuation != Continuation::Done && matches!(result, Ok(None)) {
            self.after = self
                .candidates
                .last()
                .filter(|file| Some(&file.path) != self.preferred.as_ref())
                .map(|file| file.path.clone());
            return None;
        }
        self.continuation = Continuation::Done;
        Some((self.slot, result))
    }

    fn try_page(
        &mut self,
        reader: &RecoveryReader,
        writer: Option<&CacheWriter>,
    ) -> CacheResult<Option<RecoveredFile>> {
        for (index, candidate) in self.candidates.iter_mut().enumerate() {
            if reader.source.is_cancelled() {
                break;
            }
            #[cfg(any(test, feature = "test-support"))]
            {
                self.checked += 1;
            }
            let Some(read) = reader.source.read_source(
                &mut self.stage,
                writer,
                &candidate.path,
                reader.scope.source_identity(candidate, self.oid),
                self.oid,
            )?
            else {
                continue;
            };
            if reader.remember {
                candidate.observation = read.observation(self.oid, candidate.prior);
            }
            if reader
                .disproved
                .record(candidate.prior, &candidate.path, read.oid, read.proof)
                && reader.scope != RecoveryScope::Preview
                && read.oid != self.oid
            {
                self.continuation = Continuation::RetireProofs;
                self.candidates.truncate(index + 1);
                return Ok(None);
            }
            if read.oid == self.oid {
                return Ok(Some(RecoveredFile {
                    size: read.proof.size,
                    publication: read.publication.map(LocalPublication::finish).transpose()?,
                }));
            }
        }
        Ok(None)
    }
}

impl RecoveryBatch {
    pub(crate) fn transfer(
        sources: &RecoverySources<'_>,
        requests: impl IntoIterator<Item = (usize, Oid, Option<GatPath>)>,
    ) -> Self {
        Self::new(sources, RecoveryScope::Transfer, requests)
    }

    fn new(
        sources: &RecoverySources<'_>,
        scope: RecoveryScope,
        requests: impl IntoIterator<Item = (usize, Oid, Option<GatPath>)>,
    ) -> Self {
        let pending = requests
            .into_iter()
            .map(|(slot, oid, preferred)| Search {
                slot,
                oid,
                stage: Stage::default(),
                preferred,
                after: None,
                // Nearly every object has a single selected copy.
                candidates: Vec::with_capacity(1),
                continuation: Continuation::NextPage,
                #[cfg(any(test, feature = "test-support"))]
                checked: 0,
            })
            .collect();
        Self {
            reader: RecoveryReader {
                source: sources.source.clone(),
                disproved: sources.disproved.clone(),
                scope,
                remember: sources.observations.is_some(),
            },
            pending,
            started: false,
        }
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(usize) -> bool) {
        self.pending.retain(|search| keep(search.slot));
    }

    /// Unguarded transfers and repair publish into a cache shared with
    /// concurrent checkouts. Yield at a contradiction, commit the exact
    /// invalidations in one transaction, then resume only those searches.
    /// A preview or a checkout holding mutation authority handles its own
    /// observations and never opens a second writer.
    pub(crate) fn prepare(
        &mut self,
        sources: &mut RecoverySources<'_>,
        mut accept: impl FnMut(&Oid, &GatPath) -> bool,
    ) -> Result<bool, RecoveryFailure> {
        if self.pending.is_empty() || self.reader.source.is_cancelled() {
            return Ok(false);
        }
        if !self.started {
            sources
                .start(self.reader.scope, &mut self.pending)
                .map_err(|source| RecoveryFailure {
                    slot: self.pending[0].slot,
                    oid: self.pending[0].oid,
                    source,
                })?;
            self.started = true;
        }
        let limit = (VERIFY_WINDOW / self.pending.len()).clamp(1, 32);
        if let Some(first) = self
            .pending
            .iter()
            .filter(|search| search.continuation == Continuation::RetireProofs)
            .min_by_key(|search| search.slot)
        {
            sources
                .retire_proofs(self.reader.scope)
                .map_err(|source| RecoveryFailure {
                    slot: first.slot,
                    oid: first.oid,
                    source,
                })?;
        }
        for search in &mut self.pending {
            if self.reader.source.is_cancelled() {
                return Ok(false);
            }
            if search.candidates.is_empty() {
                // Other callers can fall back to a transfer or a later retry.
                // A preview makes its final decision from this lookup.
                if let Err(error) = sources.fill_page(search, limit, &mut accept)
                    && self.reader.scope == RecoveryScope::Preview
                {
                    return Err(RecoveryFailure {
                        slot: search.slot,
                        oid: search.oid,
                        source: crate::CacheError::WorktreeState(Box::new(error)),
                    });
                }
                // Remember only lookaheads that found another candidate.
                // A successful search supersedes the miss before the next
                // checkout window. Unique misses cost no extra storage.
                if self.reader.scope == RecoveryScope::Preview && !search.candidates.is_empty() {
                    sources
                        .preview
                        .entry(search.oid)
                        .or_insert(ObjectVerification::Missing);
                }
            }
        }
        if let Index::Lock {
            prior: Some(store), ..
        } = &sources.index
        {
            // A read-only preview can still hash the lock's candidates
            // without stat shortcuts. Repair must first account for them.
            let _ = Self::load_priors(store, &mut self.pending);
        }
        Ok(true)
    }

    fn load_priors(store: &StateStore, pending: &mut [Search]) -> Result<(), StateStoreError> {
        let files = pending
            .iter_mut()
            .flat_map(|search| &mut search.candidates)
            .map(|file| (&file.path, &mut file.prior));
        store.load_recovery_priors(files)
    }

    /// Keep SQLite on the coordinator. A worker can read one group while
    /// the coordinator loads the next group's proofs. Each comparison
    /// still uses the identity that preceded the read.
    fn read_with_priors(
        store: &StateStore,
        source: &WorktreeSource,
        pending: &mut [Search],
        mut read: impl FnMut(&mut [Search]) + Send,
    ) -> Result<(), (usize, StateStoreError)> {
        let load = |group: &mut [Search]| {
            Self::load_priors(store, group).map_err(|error| (group[0].slot, error))
        };
        let mut groups = pending
            .chunks_mut(PRIOR_BATCH)
            .take_while(|_| !source.is_cancelled());
        let Some(mut ready) = groups.next() else {
            return Ok(());
        };
        load(ready)?;
        for next in groups {
            rayon::in_place_scope(|scope| {
                scope.spawn(|_| read(ready));
                load(next)
            })?;
            ready = next;
        }
        read(ready);
        Ok(())
    }

    /// Return only completed searches. A cancelled read never implies a
    /// miss, even when it happened to be the last candidate on the page.
    pub(crate) fn run(
        &mut self,
        writer: Option<&CacheWriter>,
        sources: Option<&mut RecoverySources<'_>>,
        on_complete: impl Fn(usize) + Sync,
    ) -> Vec<SearchResult> {
        let mut results = Vec::with_capacity(self.pending.len());
        let mut read = |pending: &mut [Search]| {
            results.par_extend(pending.par_iter_mut().filter_map(|search| {
                let (slot, result) = search.advance(&self.reader, writer)?;
                if matches!(result, Ok(None)) && self.reader.source.is_cancelled() {
                    return None;
                }
                if result.is_ok() {
                    on_complete(slot);
                }
                Some((slot, result))
            }));
        };
        if let Some(Index::Repair {
            prior: Some(store), ..
        }) = sources.as_deref().map(|s| &s.index)
        {
            if let Err((slot, error)) =
                Self::read_with_priors(store, &self.reader.source, &mut self.pending, read)
            {
                // In-flight reads have joined. Keep their results and
                // refutations, but never start a group with unknown priors.
                results.push((slot, Err(crate::CacheError::WorktreeState(Box::new(error)))));
                self.pending.clear();
            }
        } else {
            read(&mut self.pending);
        }
        self.finish_page(sources.and_then(|sources| sources.observations.as_mut()));
        results
    }

    /// Refill searches on the coordinator as each worker returns its
    /// page. A late read cannot hold up an earlier download.
    fn stream(
        &mut self,
        writer: &CacheWriter,
        sources: &mut RecoverySources<'_>,
        mut complete: impl FnMut(SearchResult) -> Option<usize>,
    ) {
        let pending = std::mem::take(&mut self.pending);
        let limit = (VERIFY_WINDOW / pending.len()).clamp(1, 32);
        // Workers only need the cutoff. The coordinator keeps ownership
        // of the error and still accepts receipts from in-flight work.
        let frontier = AtomicUsize::new(usize::MAX);
        let admitted = |slot| slot < frontier.load(Ordering::Relaxed);
        let run = |mut search: Search| {
            if !admitted(search.slot) {
                return None;
            }
            let result = search.advance(&self.reader, Some(writer));
            Some((search, result))
        };
        let mut accept = |(mut search, result): (Search, Option<SearchResult>)| {
            search.finish_page(&self.reader.source.root, sources.observations.as_mut());
            let result = if let Some(result) = result {
                result
            } else if admitted(search.slot) && !self.reader.source.is_cancelled() {
                if search.continuation == Continuation::RetireProofs {
                    self.pending.push(search);
                    return;
                }
                // A transfer can proceed without an optional alternate.
                let _ = sources.fill_page(&mut search, limit, &mut |_, _| true);
                if !search.candidates.is_empty() {
                    self.pending.push(search);
                    return;
                }
                (search.slot, Ok(None))
            } else {
                return;
            };
            if let Some(stop) = complete(result) {
                frontier.fetch_min(stop, Ordering::Relaxed);
            }
        };
        // Never block a Rayon worker waiting for its own pool.
        if pending.len() == 1 || rayon::current_thread_index().is_some() {
            pending.into_iter().filter_map(run).for_each(accept);
        } else {
            rayon::in_place_scope(|scope| {
                let (sender, receiver) = std::sync::mpsc::channel();
                scope.spawn(move |_| {
                    pending.into_par_iter().filter_map(run).for_each(|result| {
                        let _ = sender.send(result);
                    });
                });
                for result in receiver {
                    accept(result);
                }
            });
        }
        self.pending.retain(|search| admitted(search.slot));
    }

    fn finish_page(&mut self, mut proofs: Option<&mut WorktreeProofs>) {
        self.pending.retain_mut(|search| {
            search.finish_page(&self.reader.source.root, proofs.as_deref_mut());
            search.continuation != Continuation::Done
        });
    }
}

impl Search {
    fn finish_page(&mut self, root: &Arc<Path>, proofs: Option<&mut WorktreeProofs>) {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_status_probes(std::mem::take(&mut self.checked));
        if let Some(proofs) = proofs {
            for file in self.candidates.drain(..) {
                if let Some(observed) = file.observation {
                    proofs.record(root, file.path, self.oid, file.prior, observed);
                }
            }
        }
        self.candidates.clear();
    }
}

impl<'a> RecoverySources<'a> {
    fn new(
        source: WorktreeSource,
        index: Index<'a>,
        eligible: impl FnMut(&GatPath) -> bool + 'a,
    ) -> Self {
        Self {
            source,
            index,
            eligible: Box::new(eligible),
            observations: None,
            disproved: DisprovedStats::default(),
            retired_proofs: false,
            replacements: ReplacementCheckpoint::default(),
            preview: HashMap::new(),
        }
    }

    #[must_use]
    pub fn from_store(
        source: WorktreeSource,
        store: &'a StateStore,
        selection: &'a Selection,
        eligible: impl FnMut(&GatPath) -> bool + 'a,
    ) -> Self {
        Self::new(
            source,
            Index::Store(crate::state::CopyQuery::new(store, selection)),
            eligible,
        )
    }

    /// Preview the same working files as the checkout cursor. The mirror
    /// already supplies each copy's prior ID in the reverse lookup.
    #[must_use]
    pub fn preview_from_store(
        source: WorktreeSource,
        store: &'a StateStore,
        selection: &'a Selection,
        dirty_only: bool,
    ) -> Self {
        let query = crate::state::CopyQuery::new(store, selection).dirty_only(dirty_only);
        Self::new(source, Index::Store(query), |_| true)
    }

    #[must_use]
    pub fn from_lock(
        source: WorktreeSource,
        lock: &'a ValidatedLock,
        selection: &'a Selection,
        prior: Option<&'a StateStore>,
    ) -> Self {
        Self::new(
            source,
            Index::Lock {
                lock,
                selection,
                prior,
                sorted: OnceCell::new(),
            },
            |_| true,
        )
    }

    /// Reuse coherent reads during an upcoming validating checkout. Other
    /// consumers discard candidate data at the end of each bounded page.
    #[must_use]
    pub fn for_validation(mut self) -> Self {
        self.observations = Some(WorktreeProofs::default());
        self
    }

    /// A later search can disprove an earlier stat-only match. Replay
    /// those paths through validation with the observations still attached.
    pub fn mismatched_sources(&self) -> impl Iterator<Item = &GatPath> {
        self.observations
            .iter()
            .flat_map(WorktreeProofs::mismatches)
    }

    /// Only a preview needs to replay earlier decisions. A later window
    /// may already have consumed the observation for a changed path.
    #[must_use]
    pub fn take_preview_replays(&mut self) -> Vec<MaterializedRow> {
        let mut rows = self.disproved.take();
        if let Some(proofs) = &self.observations {
            rows.retain(|row| proofs.needs_replay(row.path()));
        }
        rows.sort_unstable_by(|a, b| a.path().cmp(b.path()));
        rows
    }

    /// Only skip a transfer window if the entire selection is absent.
    /// A later window can see a newly created source. Lock-based recovery
    /// must never use a stale mirror to rule out a working copy.
    pub(crate) fn may_have_sources(&self) -> bool {
        match &self.index {
            Index::Store(query) => {
                !self.source.empty_checkout()
                    && !query
                        .all_absent(self.source.absence_probe())
                        .unwrap_or(false)
            }
            Index::Lock { .. } | Index::Repair { .. } => true,
        }
    }

    /// The selection may include an occupied directory. Rule out just
    /// this window when every request names its only eligible source and
    /// every such source is absent. A stale representative proves nothing.
    fn missing_representatives(&self, requests: &[(usize, Oid, GatPath)]) -> bool {
        let Index::Store(query) = &self.index else {
            return false;
        };
        let mut absent = self.source.absence_probe();
        requests.len() > 1
            && query.proves_unique_oids()
            && requests.iter().all(|(_, oid, path)| {
                matches!(query.preferred(*oid, path, false), Ok(Some(_))) && absent(path).is_some()
            })
    }

    /// Report each object's publication, final miss or error as soon as
    /// it is known. The coordinator retains ownership of cache receipts
    /// and returns the first slot excluded from further searches, if any.
    /// Already running searches always report their publications.
    pub fn recover_selected(
        &mut self,
        writer: &CacheWriter,
        requests: impl Into<Vec<(usize, Oid, GatPath)>>,
        mut complete: impl FnMut(usize, CacheResult<Option<CachePublication>>) -> Option<usize>,
    ) {
        let requests = requests.into();
        if !self.may_have_sources() || self.missing_representatives(&requests) {
            let mut frontier = usize::MAX;
            for (slot, _, _) in requests {
                if self.source.is_cancelled() {
                    break;
                }
                if slot < frontier
                    && let Some(stop) = complete(slot, Ok(None))
                {
                    frontier = frontier.min(stop);
                }
            }
            return;
        }
        let mut batch = RecoveryBatch::transfer(
            self,
            requests
                .into_iter()
                .map(|(slot, oid, path)| (slot, oid, Some(path))),
        );
        loop {
            match batch.prepare(self, |_, _| true) {
                Ok(false) => break,
                Ok(true) => batch.stream(writer, self, |(slot, result)| {
                    complete(
                        slot,
                        result.map(|file| file.and_then(|hit| hit.publication)),
                    )
                }),
                Err(failure) => {
                    // Finish any earlier searches still waiting for a page.
                    let stop = complete(failure.slot, Err(failure.source));
                    batch.retain(|slot| {
                        slot < failure.slot && stop.is_none_or(|limit| slot < limit)
                    });
                }
            }
        }
    }

    /// Select preferred copies and protect the affected destinations once,
    /// before workers start. Later pages only narrow these same searches.
    fn start(&mut self, scope: RecoveryScope, pending: &mut [Search]) -> CacheResult<()> {
        match (&self.index, scope) {
            (Index::Store(query), RecoveryScope::Transfer) => {
                let protect = self
                    .replacements
                    .required(|| query.has_dirty())
                    .map_err(|error| crate::CacheError::WorktreeState(Box::new(error)))?;
                for search in pending.iter_mut() {
                    // Without a verified representative, search all eligible
                    // copies in path order, retaining the checkpoint.
                    if let Some(path) = search.preferred.take()
                        && (self.eligible)(&path)
                        && let Ok(Some(copy)) = query.preferred(search.oid, &path, protect)
                    {
                        if copy.standalone {
                            search.continuation = Continuation::Done;
                        } else {
                            search.preferred = Some(path.clone());
                        }
                        search.candidates.push(Candidate {
                            path,
                            prior: copy.prior,
                            observation: None,
                        });
                    }
                }
                if !protect {
                    return Ok(());
                }
            }
            // Repair follows the current lock, even with an out-of-date mirror.
            (Index::Repair { prior: Some(_), .. }, RecoveryScope::Repair) => {}
            // Checkout has a pass checkpoint. Preview never publishes.
            _ => return Ok(()),
        }
        let targets = pending
            .iter()
            .filter(|search| search.continuation == Continuation::NextPage)
            .map(|search| search.oid);
        self.replacements.protect(&self.source.root, targets)
    }

    fn retire_proofs(&mut self, scope: RecoveryScope) -> CacheResult<()> {
        let layout = crate::RepositoryLayout::at(self.source.root.to_path_buf());
        self.retired_proofs |= match scope {
            RecoveryScope::Preview => false,
            RecoveryScope::Checkout => self.disproved.retire_with(&layout, || Ok(()))?,
            RecoveryScope::Transfer | RecoveryScope::Repair => self.disproved.retire(&layout)?,
        };
        Ok(())
    }

    /// An earlier preview either supplied the object or exhausted the
    /// selection. Unseen IDs and single-path misses have no entry.
    #[must_use]
    pub fn preview_status(&self, oid: &Oid) -> Option<ObjectVerification> {
        self.preview.get(oid).copied()
    }

    fn preview_publications(&mut self, oids: impl Iterator<Item = Oid>) {
        self.preview
            .extend(oids.map(|oid| (oid, ObjectVerification::Valid)));
    }

    /// Validate the next window of the same read-only preview. Recheck
    /// each observation against the current leaf before consuming it.
    #[must_use]
    pub fn preview_files(
        &mut self,
        checks: &[WorktreeCheck<'_>],
        validation: &mut WorktreeValidation<'_>,
        on_match: impl Fn() + Sync,
    ) -> WorktreeBatch {
        self.preview_files_while(checks, validation, on_match, || ())
            .0
    }

    /// The coordinator can read the next window while workers verify this one.
    #[must_use]
    pub fn preview_files_while<T>(
        &mut self,
        checks: &[WorktreeCheck<'_>],
        validation: &mut WorktreeValidation<'_>,
        on_match: impl Fn() + Sync,
        prefetch: impl FnOnce() -> T,
    ) -> (WorktreeBatch, T) {
        let root = &self.source.root;
        let prior = self
            .observations
            .as_mut()
            .map_or_else(Vec::new, |proofs| proofs.take(root, checks));
        let (batch, next) = validation.verify_window(
            &self.source,
            checks,
            super::verification::WindowProofs {
                files: prior,
                preview: Some(&self.preview),
            },
            on_match,
            prefetch,
        );
        self.preview_publications(batch.recovered.iter().copied());
        (batch, next)
    }

    fn fill_page(
        &mut self,
        search: &mut Search,
        limit: usize,
        accept: &mut impl FnMut(&Oid, &GatPath) -> bool,
    ) -> Result<(), StateStoreError> {
        let oid = search.oid;
        let after = search.after.as_ref();
        let page = &mut search.candidates;
        let mut visit = |path: GatPath, prior| {
            if (self.eligible)(&path) && accept(&oid, &path) {
                page.push(Candidate {
                    path,
                    prior,
                    observation: None,
                });
            }
            page.len() < limit && !self.source.is_cancelled()
        };
        let mut visit_copies = |copies: &[EntryRef<'_>]| {
            let start = copies.partition_point(|entry| {
                entry.oid < oid
                    || (entry.oid == oid
                        && after.is_some_and(|p| entry.path.as_str() <= p.as_str()))
            });
            for entry in &copies[start..] {
                if entry.oid != oid || !visit(entry.path.to_owned(), None) {
                    break;
                }
            }
        };
        match &mut self.index {
            Index::Store(query) => {
                if let Err(error) = query.visit(oid, search.preferred.as_ref(), after, visit) {
                    // A partial page cannot authorize publication or adoption.
                    page.clear();
                    search.continuation = Continuation::Done;
                    return Err(error);
                }
            }
            Index::Repair { groups, .. } => visit_copies(groups[search.slot]),
            Index::Lock {
                lock,
                selection,
                sorted,
                ..
            } => visit_copies(sorted.get_or_init(|| lock.copies_by_oid(Some(selection)))),
        }
        search.continuation = if page.len() == limit {
            Continuation::NextPage
        } else {
            Continuation::Done
        };
        Ok(())
    }
}

/// A transfer that disproved a stat must recheck the selected revision
/// even if it committed every invalidation before publishing.
#[derive(Default)]
#[must_use]
pub struct RecoveryEvidence {
    retired: bool,
    pending: Vec<MaterializedRow>,
}

impl RecoveryEvidence {
    pub fn merge(&mut self, other: Self) {
        self.retired |= other.retired;
        self.pending.extend(other.pending);
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.retired && self.pending.is_empty()
    }

    /// Cancelled and failed searches can stop before the next page.
    #[must_use]
    pub fn pending(&self) -> &[MaterializedRow] {
        &self.pending
    }
}

/// Completed searches and evidence survive a later ledger failure.
#[derive(Default)]
pub struct CacheRepairBatch {
    pub results: Vec<CacheResult<bool>>,
    pub disproved: Vec<MaterializedRow>,
    pub state_error: Option<StateStoreError>,
}

impl CacheClient {
    /// After an ordered checkout pass, rule out objects with no matching
    /// working file before querying the ledger. A hit still requires an
    /// eligible source and a verified read.
    #[must_use]
    pub fn may_have_working_copy(&self, oid: &Oid) -> bool {
        self.matches.borrow().may_contain(oid)
    }

    /// Hand off observations for checkout. The caller must retire disproved
    /// stat shortcuts even if a failed transfer prevents checkout.
    pub fn prepare_checkout(&self, sources: RecoverySources<'_>) -> RecoveryEvidence {
        if let Some(proofs) = sources.observations {
            self.worktree_proofs.replace(proofs);
        }
        RecoveryEvidence {
            retired: sources.retired_proofs,
            pending: sources.disproved.take(),
        }
    }

    /// Recover distinct missing objects from this selection. Persist
    /// successful publications together, including on partial failure.
    #[must_use]
    pub fn recover_files(
        &self,
        sources: &mut RecoverySources<'_>,
        oids: &[Oid],
        mode: RecoveryMode,
        accept: impl FnMut(&Oid, &GatPath) -> bool,
    ) -> Vec<CacheResult<bool>> {
        let mut results: Vec<_> = (0..oids.len()).map(|_| Ok(false)).collect();
        self.recover_window(
            sources,
            oids.iter().copied().enumerate(),
            mode,
            accept,
            |_| {},
            |slot, result| results[slot] = result,
        );
        if mode == RecoveryMode::Preview {
            sources.preview_publications(
                oids.iter()
                    .zip(&results)
                    .filter_map(|(&oid, result)| matches!(result, Ok(true)).then_some(oid)),
            );
        }
        results
    }

    /// Restore absent objects from path-ordered groups in the current
    /// lock. Each nonempty group contains the copies of one distinct object.
    /// Report the file count of each completed search, even after cancellation.
    #[must_use]
    pub fn repair_files(
        &self,
        source: WorktreeSource,
        groups: &[&[EntryRef<'_>]],
        prior: Option<&StateStore>,
        on_complete: impl Fn(usize) + Sync,
    ) -> CacheRepairBatch {
        let mut repair = CacheRepairBatch {
            results: Vec::with_capacity(groups.len()),
            ..Default::default()
        };
        let mut sources = RecoverySources::new(source, Index::Repair { groups, prior }, |_| true);
        let requests = groups
            .iter()
            .enumerate()
            .filter_map(|(slot, entries)| entries.first().map(|entry| (slot, entry.oid)));
        self.recover_window(
            &mut sources,
            requests,
            RecoveryMode::Publish,
            |_, _| true,
            |slot| on_complete(groups[slot].len()),
            |_, result| match result {
                Err(crate::CacheError::WorktreeState(error)) => {
                    repair.state_error.get_or_insert(*error);
                }
                other => repair.results.push(other),
            },
        );
        repair.disproved = sources.disproved.take();
        repair
    }

    fn recover_window(
        &self,
        sources: &mut RecoverySources<'_>,
        requests: impl Iterator<Item = (usize, Oid)>,
        mode: RecoveryMode,
        mut accept: impl FnMut(&Oid, &GatPath) -> bool,
        on_complete: impl Fn(usize) + Sync,
        mut report: impl FnMut(usize, CacheResult<bool>),
    ) {
        if matches!(mode, RecoveryMode::Preview | RecoveryMode::PrepareCheckout) {
            sources.observations.get_or_insert_default();
        }
        // Recheck the root for each window. An empty checkout needs neither
        // the preview's copy index nor owned paths for recovery workers.
        if sources.source.empty_checkout() {
            for (slot, _) in requests {
                if sources.source.is_cancelled() {
                    break;
                }
                on_complete(slot);
                report(slot, Ok(false));
            }
            return;
        }
        let writer = mode.writer(self);
        let scope = match sources.index {
            Index::Repair { .. } => RecoveryScope::Repair,
            _ if mode == RecoveryMode::Preview => RecoveryScope::Preview,
            _ => RecoveryScope::Checkout,
        };
        let mut batch = RecoveryBatch::new(
            sources,
            scope,
            requests.map(|(slot, oid)| (slot, oid, None)),
        );
        if writer.is_some() {
            let rejected = self.rejected_staging.borrow();
            for search in &mut batch.pending {
                search.stage = Stage::resume(&search.oid, &rejected);
            }
        }
        let mut publications = Vec::new();
        while batch
            .prepare(sources, &mut accept)
            .unwrap_or_else(|failure| {
                report(failure.slot, Err(failure.source));
                false
            })
        {
            for (slot, result) in batch.run(writer.as_ref(), Some(sources), &on_complete) {
                report(
                    slot,
                    result.map(|file| {
                        let Some(file) = file else {
                            return false;
                        };
                        publications.extend(file.publication);
                        true
                    }),
                );
            }
        }
        self.record_publications(&publications);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::object::{hash_file_call_count, with_exclusive_hash_file_call_count};
    use crate::lock::test_support::validated_lock;
    use crate::{MaterializedRow, RepositoryLayout, StateMutation};
    use gat_core::lock::{Entry, Lock};

    #[test]
    fn trusted_preview_skips_an_unreadable_clean_proof_before_a_dirty_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let oid = Oid::from_bytes(*blake3::hash(b"payload").as_bytes());
        let entries = ["a", "b", "z"].map(|name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid,
        });
        let mut store = StateStore::open(&repo).unwrap();
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        store.upsert_many(&entries[1..2]).unwrap();
        rusqlite::Connection::open(repo.materialized_db_path())
            .unwrap()
            .execute(
                "UPDATE state SET materialized_proof = 'invalid' WHERE path = 'b'",
                [],
            )
            .unwrap();
        std::fs::write(tmp.path().join("z"), b"payload").unwrap();

        let selection = Selection::root();
        let root = repo.resolve_cache_root(None);
        let cache = root.preview_client();
        let mut sources = RecoverySources::preview_from_store(
            repo.worktree_client().source(),
            &store,
            &selection,
            true,
        );
        let results =
            cache.recover_files(&mut sources, &[oid], RecoveryMode::Preview, |_, path| {
                path != &entries[0].path
            });
        assert!(matches!(results.as_slice(), [Ok(true)]));
        assert!(!root.presence().contains(&oid));

        // A checkout's optional recovery lookup still discards a partial page.
        let mut sources = RecoverySources::from_store(
            repo.worktree_client().source(),
            &store,
            &selection,
            |_| true,
        );
        let results = root.open_client().recover_files(
            &mut sources,
            &[oid],
            RecoveryMode::Publish,
            |_, _| true,
        );
        assert!(matches!(results.as_slice(), [Ok(false)]));
    }

    #[test]
    fn an_empty_preview_leaves_copy_lookup_lazy_until_a_later_window() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let cache = repo.resolve_cache_root(None).open_client();
        let oid = Oid::from_bytes(*blake3::hash(b"payload").as_bytes());
        let lock = validated_lock(&Lock {
            entries: vec![Entry {
                path: GatPath::parse_canonical("copy").unwrap(),
                oid,
            }],
        });
        let selection = Selection::root();
        let mut sources =
            RecoverySources::from_lock(repo.worktree_client().source(), &lock, &selection, None);
        let missing = cache.recover_files(&mut sources, &[oid], RecoveryMode::Preview, |_, _| {
            panic!("an empty checkout cannot offer a candidate")
        });
        assert!(matches!(missing.as_slice(), [Ok(false)]));
        assert!(sources.preview_status(&oid).is_none());
        assert!(matches!(&sources.index, Index::Lock { sorted, .. } if sorted.get().is_none()));

        std::fs::write(tmp.path().join("copy"), b"payload").unwrap();
        let found = cache.recover_files(&mut sources, &[oid], RecoveryMode::Preview, |_, _| true);
        assert!(matches!(found.as_slice(), [Ok(true)]));
    }

    #[test]
    fn empty_repair_counts_each_copy_and_checks_cancellation_between_objects() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let cache = repo.resolve_cache_root(None).open_client();
        let entries = [("a", 1), ("b", 1), ("c", 2)].map(|(name, byte)| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: Oid::from_bytes([byte; 32]),
        });
        let copies = entries.each_ref().map(Entry::as_borrowed);
        let groups = [&copies[..2], &copies[2..]];
        let completed = Arc::new(AtomicUsize::new(0));
        let progress = completed.clone();
        let source = repo
            .worktree_client()
            .source()
            .with_cancellation(move || progress.load(Ordering::Relaxed) != 0);
        let batch = cache.repair_files(source, &groups, None, |count| {
            completed.fetch_add(count, Ordering::Relaxed);
        });
        assert!(matches!(batch.results.as_slice(), [Ok(false)]));
        assert_eq!(completed.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn an_empty_root_covers_more_leaf_names_than_the_seek_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes(*blake3::hash(b"payload").as_bytes());
        let entries: Vec<_> = (0..256)
            .map(|n| Entry {
                path: GatPath::parse_canonical(&format!("file-{n:03}")).unwrap(),
                oid,
            })
            .collect();
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        std::fs::write(tmp.path().join("gat.lock"), b"payload").unwrap();
        let selection = Selection::root();
        let mut sources = RecoverySources::from_store(
            repo.worktree_client().source(),
            &store,
            &selection,
            |_| true,
        );
        assert!(!sources.may_have_sources());

        // A later window must reconsider the same root. An entry sharing
        // the lock's prefix is eligible, as is a copy beyond the probe.
        let extra = tmp.path().join("gat.lock.bak");
        std::fs::write(&extra, b"unrelated").unwrap();
        assert!(sources.may_have_sources());
        std::fs::remove_file(extra).unwrap();
        std::fs::write(tmp.path().join("file-255"), b"payload").unwrap();
        let root = repo.resolve_cache_root(None);
        sources.recover_selected(
            &root.writer(),
            [(0, oid, entries[0].path.clone())],
            |_, result| {
                assert!(result.unwrap().is_some());
                None
            },
        );
        assert_eq!(
            std::fs::read(root.object_path_for_test(&oid)).unwrap(),
            b"payload"
        );
    }

    #[test]
    fn an_absent_batch_requires_current_representatives_and_no_selected_alternates() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let selection = Selection::root();
        let levels = crate::lock::LockShardLevels::FLAT;
        let [a, b] = ["data/a", "data/b"].map(|name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: Oid::from_bytes(*blake3::hash(name.as_bytes()).as_bytes()),
        });
        let requests = [(0, a.oid, a.path.clone()), (1, b.oid, b.path.clone())];
        let mut alternate = a.clone();
        alternate.path = GatPath::parse_canonical("data/z").unwrap();
        store.upsert_desired_for_test(&[a, b], levels).unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("untracked"), b"unrelated").unwrap();
        {
            let sources = RecoverySources::from_store(
                repo.worktree_client().source(),
                &store,
                &selection,
                |_| true,
            );
            assert!(sources.missing_representatives(&requests));
            let mut stale = requests.clone();
            stale[0].2 = alternate.path.clone();
            assert!(!sources.missing_representatives(&stale));
            std::fs::write(data.join("b"), b"data/b").unwrap();
            assert!(!sources.missing_representatives(&requests));
            std::fs::remove_file(data.join("b")).unwrap();
        }

        store.upsert_desired_for_test(&[alternate], levels).unwrap();
        std::fs::write(data.join("z"), b"data/a").unwrap();
        let mut sources = RecoverySources::from_store(
            repo.worktree_client().source(),
            &store,
            &selection,
            |_| true,
        );
        assert!(!sources.missing_representatives(&requests));
        let mut outcomes = [None; 2];
        let root = repo.resolve_cache_root(None);
        sources.recover_selected(&root.writer(), requests, |slot, result| {
            outcomes[slot] = Some(result.unwrap().is_some());
            None
        });
        assert_eq!(outcomes, [Some(true), Some(false)]);
    }

    #[test]
    fn empty_subtrees_skip_recovery_until_a_selected_source_appears() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let root = repo.resolve_cache_root(None);
        let oid = Oid::from_bytes(*blake3::hash(b"payload").as_bytes());
        let entry = |name: &str| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid,
        };
        let mut entries: Vec<_> = (0..4096)
            .map(|n| entry(&format!("data/missing/{n:04}")))
            .collect();
        entries.extend((0..10).map(|n| entry(&format!("data/missing-{n}/copy"))));
        entries.push(entry("other/copy"));
        let mut store = StateStore::open(&repo).unwrap();
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let selection = Selection::root();
        let mut sources = RecoverySources::from_store(
            repo.worktree_client().source(),
            &store,
            &selection,
            |_| true,
        );
        assert!(!sources.may_have_sources());
        let empty = tmp.path().join("data/missing");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(!sources.may_have_sources());
        let untracked = empty.join("untracked");
        std::fs::write(&untracked, b"unrelated").unwrap();
        assert!(
            sources.may_have_sources(),
            "a nonempty directory is inconclusive"
        );
        std::fs::remove_file(untracked).unwrap();
        let requests = || [(2, oid, entries[0].path.clone())];
        let mut replies = Vec::new();
        let before = super::super::test_support::status_probes();
        sources.recover_selected(&root.writer(), requests(), |slot, result| {
            replies.push((slot, result.unwrap().is_some()));
            None
        });
        assert_eq!(super::super::test_support::status_probes(), before);
        assert_eq!(replies, [(2, false)]);
        assert!(!root.presence().contains(&oid));

        std::fs::create_dir(tmp.path().join("other")).unwrap();
        std::fs::write(tmp.path().join("other/copy"), b"payload").unwrap();
        assert!(sources.may_have_sources());
        sources.recover_selected(&root.writer(), requests(), |slot, result| {
            replies.push((slot, result.unwrap().is_some()));
            None
        });
        assert_eq!(replies, [(2, false), (2, true)]);
        assert_eq!(
            std::fs::read(root.object_path_for_test(&oid)).unwrap(),
            b"payload"
        );
    }

    #[test]
    fn a_probe_cannot_skip_a_punctuation_sibling_or_a_later_include() {
        use gat_core::globs::GatGlobPattern;
        use gat_core::lexical_path::GatSubpath;

        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let entries = ["a", "a-copy", "dir/file", "last/copy"].map(|name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: Oid::from_bytes([7; 32]),
        });
        let mut store = StateStore::open(&repo).unwrap();
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        std::fs::write(tmp.path().join("a-copy"), b"present").unwrap();
        let possible = |includes: &[&str]| {
            let selection = Selection::from_scope_patterns(
                GatSubpath::Root,
                includes
                    .iter()
                    .map(|name| GatGlobPattern::parse(name).unwrap())
                    .collect(),
                Vec::new(),
            );
            RecoverySources::from_store(repo.worktree_client().source(), &store, &selection, |_| {
                true
            })
            .may_have_sources()
        };
        assert!(possible(&[]));
        assert!(!possible(&["a", "dir/**", "last/**"]));
        std::fs::create_dir(tmp.path().join("last")).unwrap();
        std::fs::write(tmp.path().join("last/copy"), b"present").unwrap();
        assert!(possible(&["a", "dir/**", "last/**"]));
        assert!(!possible(&["dir/**"]));
    }

    #[test]
    fn a_stopped_stream_does_not_dispatch_queued_searches() {
        // Run inside Rayon to exercise serial dispatch, where no later
        // search can already be in flight when the first reply arrives.
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                let tmp = tempfile::tempdir().unwrap();
                let repo = RepositoryLayout::at(tmp.path().to_owned());
                let root = repo.resolve_cache_root(None);
                let entries = ["first", "later"].map(|name| {
                    std::fs::write(tmp.path().join(name), name).unwrap();
                    Entry {
                        path: GatPath::parse_canonical(name).unwrap(),
                        oid: Oid::from_bytes(*blake3::hash(name.as_bytes()).as_bytes()),
                    }
                });
                let mut store = StateStore::open(&repo).unwrap();
                store
                    .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
                    .unwrap();
                let selection = Selection::root();
                let mut sources = RecoverySources::from_store(
                    repo.worktree_client().source(),
                    &store,
                    &selection,
                    |_| true,
                );
                let requests = entries
                    .iter()
                    .enumerate()
                    .map(|(slot, entry)| (slot, entry.oid, entry.path.clone()))
                    .collect::<Vec<_>>();
                let mut replies = Vec::new();
                sources.recover_selected(&root.writer(), requests, |slot, result| {
                    replies.push((slot, result.unwrap().is_some()));
                    Some(1)
                });
                assert_eq!(replies, [(0, true)]);
                assert!(!root.presence().contains(&entries[1].oid));
            });
    }

    #[test]
    fn retiring_a_disproved_copy_preserves_the_search_cursor_and_earlier_replies() {
        for fail in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = RepositoryLayout::at(tmp.path().to_owned());
            let cache = repo.resolve_cache_root(None);
            let mut store = StateStore::open(&repo).unwrap();
            let entries = ["a0", "a1", "b0", "b1", "b2"].map(|name| Entry {
                path: GatPath::parse_canonical(name).unwrap(),
                oid: Oid::from_bytes(*blake3::hash(&name.as_bytes()[..1]).as_bytes()),
            });
            for (name, bytes) in [("a1", "a"), ("b1", "x"), ("b2", "b")] {
                std::fs::write(tmp.path().join(name), bytes).unwrap();
            }
            store
                .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
                .unwrap();
            let proof = crate::file_state::observe_regular_file_no_follow(&tmp.path().join("b1"));
            let stale = MaterializedRow::from_entry(entries[3].clone(), proof);
            store.upsert_rows(std::slice::from_ref(&stale)).unwrap();
            if fail {
                rusqlite::Connection::open(repo.materialized_db_path())
                    .unwrap()
                    .execute_batch(
                        "CREATE TRIGGER reject_update BEFORE UPDATE OF materialized_proof ON state
                                    BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
                    )
                    .unwrap();
            }
            // Fail while a0 still needs an alternate. On success, encounter
            // the contradiction in the middle of the page of alternatives.
            let second = &entries[if fail { 3 } else { 2 }];
            let selection = Selection::root();
            let mut sources = RecoverySources::from_store(
                repo.worktree_client().source(),
                &store,
                &selection,
                |_| true,
            );
            let mut replies = [None, None];
            sources.recover_selected(
                &cache.writer(),
                [
                    (0, entries[0].oid, entries[0].path.clone()),
                    (1, second.oid, second.path.clone()),
                ],
                |slot, result| {
                    let stop = result.is_err().then_some(slot);
                    assert!(replies[slot].replace(result).is_none());
                    stop
                },
            );
            let [first, second_reply] = replies;
            assert!(matches!(first, Some(Ok(Some(_)))));
            let evidence = cache.open_client().prepare_checkout(sources);
            assert!(!evidence.is_empty());
            if fail {
                assert!(matches!(
                    second_reply,
                    Some(Err(crate::CacheError::WorktreeState(_)))
                ));
                assert_eq!(evidence.pending(), [stale]);
                assert!(!cache.object_path_for_test(&second.oid).exists());
            } else {
                assert!(matches!(second_reply, Some(Ok(Some(_)))));
                assert!(evidence.pending().is_empty());
                assert_eq!(
                    std::fs::read(cache.object_path_for_test(&second.oid)).unwrap(),
                    b"b"
                );
            }
        }
    }

    #[test]
    fn only_a_possible_previous_version_needs_a_replacement_checkpoint() {
        use crate::state::PendingRecovery;

        for previous in [None, Some("a"), Some("z")] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = RepositoryLayout::at(tmp.path().to_owned());
            let root = repo.resolve_cache_root(None);
            let oid = Oid::from_bytes(*blake3::hash(b"seed").as_bytes());
            let path = GatPath::parse_canonical("a").unwrap();
            let mut entries = vec![Entry {
                path: path.clone(),
                oid,
            }];
            std::fs::write(tmp.path().join("a"), b"seed").unwrap();
            let mut store = StateStore::open(&repo).unwrap();
            if let Some(name) = previous {
                let target = GatPath::parse_canonical(name).unwrap();
                if target != path {
                    entries.push(Entry {
                        path: target.clone(),
                        oid,
                    });
                }
                store
                    .upsert_many(&[Entry {
                        path: target,
                        oid: Oid::from_bytes([1; 32]),
                    }])
                    .unwrap();
            }
            StateStore::publish_repository_for_test(
                &repo,
                &Lock { entries },
                crate::lock::LockShardLevels::FLAT,
            )
            .unwrap();
            assert!(store.has_dirty().unwrap());
            // A transfer for a alone still makes the same object available
            // to a subsequent checkout of z outside this selection.
            let selection = Selection::from_scope_patterns(
                gat_core::lexical_path::GatSubpath::Path(path.clone()),
                Vec::new(),
                Vec::new(),
            );
            let mut sources = RecoverySources::from_store(
                repo.worktree_client().source(),
                &store,
                &selection,
                |_| true,
            );
            sources.recover_selected(&root.writer(), [(0, oid, path)], |_, result| {
                assert!(result.unwrap().is_some());
                None
            });
            assert_eq!(
                std::fs::read(root.object_path_for_test(&oid)).unwrap(),
                b"seed"
            );
            let saved = StateStore::open(&repo).unwrap().pending_recovery();
            if previous.is_some() {
                assert!(
                    matches!(saved, PendingRecovery::Replacements(ids) if ids.may_contain(&oid))
                );
            } else {
                assert_eq!(saved, PendingRecovery::None);
            }
        }
    }

    #[test]
    fn transfers_try_the_representative_once_then_search_both_sides_of_it() {
        use crate::worktree::test_support::status_probes;

        for (winner, probes) in [("a", 2), ("b", 1), ("z", 3), ("", 3)] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = RepositoryLayout::at(tmp.path().to_owned());
            let root = repo.resolve_cache_root(None);
            let oid = Oid::from_bytes(*blake3::hash(b"seed").as_bytes());
            let entries = ["a", "b", "z"].map(|name| {
                let bytes = if name == winner { b"seed" } else { b"edit" };
                std::fs::write(tmp.path().join(name), bytes).unwrap();
                Entry {
                    path: GatPath::parse_canonical(name).unwrap(),
                    oid,
                }
            });
            let mut store = StateStore::open(&repo).unwrap();
            store
                .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
                .unwrap();
            let selection = Selection::root();
            let mut sources = RecoverySources::from_store(
                repo.worktree_client().source(),
                &store,
                &selection,
                |_| true,
            );
            let before = status_probes();
            let visited = crate::state::test_support::snapshot().candidate_rows;
            let mut replies = Vec::new();
            sources.recover_selected(
                &root.writer(),
                [(17, oid, entries[1].path.clone())],
                |slot, result| {
                    replies.push((slot, result.unwrap().is_some()));
                    None
                },
            );
            assert_eq!(replies, [(17, !winner.is_empty())]);
            assert_eq!(status_probes() - before, probes);
            let scanned = crate::state::test_support::snapshot().candidate_rows - visited;
            // The alternate query excludes the representative in SQL.
            assert_eq!(scanned, if winner == "b" { 0 } else { entries.len() - 1 });
        }
    }

    #[test]
    fn a_failed_staging_claim_survives_checkout_windows_and_follow_up_searches() {
        for follow_up in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = RepositoryLayout::at(tmp.path().to_owned());
            let root = repo.resolve_cache_root(None);
            let oid = Oid::from_bytes(*blake3::hash(b"seed").as_bytes());
            let mut lock = Lock::default();
            for name in ["a", "b", "c"] {
                let bytes = if name == "c" { b"seed" } else { b"edit" };
                std::fs::write(tmp.path().join(name), bytes).unwrap();
                lock.entries.push(Entry {
                    path: GatPath::parse_canonical(name).unwrap(),
                    oid,
                });
            }
            let hashes = with_exclusive_hash_file_call_count(|| {
                let cache = root.open_client();
                let source = repo.worktree_client().source();
                for entry in &lock.entries {
                    if follow_up && entry.path.as_str() == "c" {
                        let selection = Selection::root();
                        let snapshot = validated_lock(&lock);
                        let mut sources =
                            RecoverySources::from_lock(source.clone(), &snapshot, &selection, None);
                        let results = cache.recover_files(
                            &mut sources,
                            &[oid],
                            RecoveryMode::Publish,
                            |_, path| path == &entry.path,
                        );
                        assert!(matches!(results.as_slice(), [Ok(true)]));
                    } else {
                        let checks = [WorktreeCheck::Desired { entry, prior: None }];
                        let batch = WorktreeValidation::rebuild(&cache).verify_files(
                            &source,
                            &checks,
                            || {},
                        );
                        assert_eq!(batch.recovered.contains(&oid), entry.path.as_str() == "c");
                    }
                }
                hash_file_call_count()
            });
            // Only a is speculative. Both later candidates hash first and
            // only c writes the winning object, wherever it was found.
            assert_eq!(hashes, 2, "follow-up search: {follow_up}");
            assert_eq!(
                std::fs::read(root.object_path_for_test(&oid)).unwrap(),
                b"seed"
            );
        }
    }

    #[test]
    fn a_failed_staging_claim_survives_candidate_page_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let root = repo.resolve_cache_root(None);
        let oid = Oid::from_bytes(*blake3::hash(b"seed").as_bytes());
        let mut lock = Lock::default();
        for index in 0..65 {
            let name = format!("copy-{index:02}");
            let bytes = if index == 64 { b"seed" } else { b"edit" };
            std::fs::write(tmp.path().join(&name), bytes).unwrap();
            lock.entries.push(Entry {
                path: GatPath::parse_canonical(&name).unwrap(),
                oid,
            });
        }
        let selection = Selection::root();
        let hashes = with_exclusive_hash_file_call_count(|| {
            let snapshot = validated_lock(&lock);
            let mut sources = RecoverySources::from_lock(
                repo.worktree_client().source(),
                &snapshot,
                &selection,
                None,
            );
            let mut replies = Vec::new();
            sources.recover_selected(
                &root.writer(),
                [(7, oid, lock.entries[0].path.clone())],
                |slot, result| {
                    replies.push((slot, result.unwrap().is_some()));
                    None
                },
            );
            assert_eq!(replies, [(7, true)]);
            assert!(sources.observations.is_none());
            let cache = root.open_client();
            assert!(cache.prepare_checkout(sources).is_empty());
            let check = WorktreeCheck::Desired {
                entry: &lock.entries[64],
                prior: None,
            };
            assert!(
                cache
                    .worktree_proofs
                    .borrow_mut()
                    .take(tmp.path(), &[check])
                    .is_empty()
            );
            hash_file_call_count()
        });
        // Every candidate after the first gets a standalone hash, even
        // the first candidate of a new page. Only the winner is restaged.
        assert_eq!(hashes, 64);
        assert_eq!(
            std::fs::read(root.object_path_for_test(&oid)).unwrap(),
            b"seed"
        );
    }

    #[test]
    fn a_failed_repair_checkpoint_is_a_state_error_and_leaves_the_source_retryable() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let store = StateStore::open(&repo).unwrap();
        let root = repo.resolve_cache_root(None);
        let entry = Entry {
            path: GatPath::parse_canonical("file").unwrap(),
            oid: Oid::from_bytes(*blake3::hash(b"payload").as_bytes()),
        };
        std::fs::write(tmp.path().join("file"), b"payload").unwrap();
        let conn = rusqlite::Connection::open(repo.materialized_db_path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_checkpoint BEFORE UPDATE OF pending_replacements
             ON reconciliation_meta BEGIN SELECT RAISE(FAIL, 'blocked'); END;",
        )
        .unwrap();
        let repair = || {
            root.open_client().repair_files(
                repo.worktree_client().source(),
                &[&[entry.as_borrowed()]],
                Some(&store),
                |_| {},
            )
        };
        let failed = repair();
        assert!(failed.state_error.is_some());
        assert!(failed.results.is_empty());
        assert!(!root.presence().contains(&entry.oid));

        conn.execute_batch("DROP TRIGGER reject_checkpoint")
            .unwrap();
        let retried = repair();
        assert!(retried.state_error.is_none());
        assert!(matches!(retried.results.as_slice(), [Ok(true)]));
        assert_eq!(
            std::fs::read(root.object_path_for_test(&entry.oid)).unwrap(),
            b"payload"
        );
    }

    #[test]
    fn repair_retains_contradictions_across_groups_for_both_hits_and_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let cache = repo.resolve_cache_root(None).open_client();
        let oid = |bytes: &[u8]| Oid::from_bytes(*blake3::hash(bytes).as_bytes());
        let entries: Vec<_> = (0..=2 * PRIOR_BATCH)
            .map(|n| {
                let name = format!("file-{n:04}");
                Entry {
                    path: GatPath::parse_canonical(&name).unwrap(),
                    oid: oid(name.as_bytes()),
                }
            })
            .collect();
        let prior = [0, PRIOR_BATCH - 1, PRIOR_BATCH, 2 * PRIOR_BATCH].map(|index| {
            let mut entry = entries[index].clone();
            let path = tmp.path().join(entry.path.as_str());
            // The first file now matches the lock, but its prior identity
            // is just as stale as those of the rejected copies.
            if index == 0 {
                std::fs::write(&path, entry.path.as_str()).unwrap();
                entry.oid = oid(b"file-past");
            } else {
                std::fs::write(&path, b"file-edit").unwrap();
            }
            let proof = crate::file_state::observe_regular_file_no_follow(&path);
            MaterializedRow::from_entry(entry, proof)
        });
        store.upsert_rows(&prior).unwrap();
        let copies: Vec<_> = entries.iter().map(Entry::as_borrowed).collect();
        let groups: Vec<_> = copies.iter().map(std::slice::from_ref).collect();
        let CacheRepairBatch {
            results,
            disproved,
            state_error,
        } = cache.repair_files(
            repo.worktree_client().source(),
            &groups,
            Some(&store),
            |_| {},
        );
        assert!(state_error.is_none());
        assert_eq!(results.len(), entries.len());
        assert!(matches!(results[0], Ok(true)));
        assert!(
            results[1..]
                .iter()
                .all(|result| matches!(result, Ok(false)))
        );
        assert!(
            disproved.is_empty(),
            "the coordinator committed every pending refutation"
        );
        let current = store
            .materialized_rows_for(prior.iter().map(MaterializedRow::path))
            .unwrap();
        assert_eq!(current.len(), prior.len());
        for (row, old) in current.iter().zip(&prior) {
            assert_eq!(row.path(), old.path());
            assert_eq!(row.oid(), old.oid());
            assert!(row.proof().is_none());
        }
    }

    #[test]
    fn repair_keeps_searching_if_a_matching_candidate_changes_before_staging() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let root = repo.resolve_cache_root(None);
        let oid = Oid::from_bytes(*blake3::hash(b"seed").as_bytes());
        let copies = ["edited", "racing", "winner"].map(|name| {
            let bytes = if name == "edited" { b"edit" } else { b"seed" };
            std::fs::write(tmp.path().join(name), bytes).unwrap();
            Entry {
                path: GatPath::parse_canonical(name).unwrap(),
                oid,
            }
        });
        let mut reads = 0;
        let _hook =
            crate::file_state::read_test_hooks::install(tmp.path().join("racing"), move |path| {
                reads += 1;
                if reads == 2 {
                    std::fs::write(path, b"lost the race").unwrap();
                }
            });
        let (publication, hashes) = with_exclusive_hash_file_call_count(|| {
            let batch = root.open_client().repair_files(
                repo.worktree_client().source(),
                &[&copies.each_ref().map(Entry::as_borrowed)],
                None,
                |_| {},
            );
            (batch.results, hash_file_call_count())
        });
        assert!(matches!(publication.as_slice(), [Ok(true)]));
        assert_eq!(hashes, 2);
        assert_eq!(
            std::fs::read(root.object_path_for_test(&oid)).unwrap(),
            b"seed"
        );
    }

    #[test]
    fn a_rebuild_keeps_only_observations_missing_from_the_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let cache = repo.resolve_cache_root(None).open_client();
        let entries = ["proven", "unknown"].map(|name| {
            std::fs::write(tmp.path().join(name), name).unwrap();
            Entry {
                path: GatPath::parse_canonical(name).unwrap(),
                oid: Oid::from_bytes(*blake3::hash(name.as_bytes()).as_bytes()),
            }
        });
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let proof = crate::file_state::observe_regular_file_no_follow(&tmp.path().join("proven"));
        let prior = MaterializedRow::from_entry(entries[0].clone(), proof);
        store.apply_batch(&[StateMutation::upsert(prior)]).unwrap();
        let selection = Selection::root();
        let mut sources = RecoverySources::from_store(
            repo.worktree_client().source(),
            &store,
            &selection,
            |_| true,
        );
        let results = cache.recover_files(
            &mut sources,
            &[entries[0].oid, entries[1].oid],
            RecoveryMode::PrepareCheckout,
            |_, _| true,
        );
        assert!(matches!(results.as_slice(), [Ok(true), Ok(true)]));
        assert!(cache.prepare_checkout(sources).is_empty());
        let proofs = cache.worktree_proofs.borrow();
        assert!(!proofs.needs_replay(&entries[0].path));
        assert!(proofs.needs_replay(&entries[1].path));
    }
}
