//! Operation-scoped cache reads: the [`CacheClient`] verification session,
//! its worker-safe verification tickets, and opaque handles for streaming
//! finalized objects out of the cache.

use super::object::{CacheError, LocalPublication, Result, cache_path_oid, read_uninterrupted};
use super::proof::{
    CacheObservation, CachePublication, CacheState, CacheStateError, ObjectVerification,
};
use crate::file_state::{StatCheck, StatProof, check_stat};
use crate::worktree::RecoveryBatch;
use gat_core::oid::Oid;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// How many oids one bounded verification window processes at a time: large
/// enough that the set-based proof lookup/persist and the parallel filesystem
/// step amortize their per-batch overhead, small enough that a huge selection never
/// materializes every oid's status/proof at once. Independent
/// of the `SQLite` bind budget, which only bounds how many physical
/// statements a *single* logical lookup/mutation of one window maps to.
///
/// Fetch's DB-free publications follow these windows, so it persists
/// freshly produced [`CachePublication`]s one window at a time.
pub const VERIFY_WINDOW: usize = 4096;

// Keep cross-window locality for shared objects without retaining every
// cache observation in a checkout or upload. Proofs remain in SQLite.
const MEMO_LIMIT: usize = 2 * VERIFY_WINDOW;

fn make_room(memo: &mut HashMap<Oid, CacheObservation>, incoming: usize) {
    if memo.len().saturating_add(incoming) > MEMO_LIMIT {
        memo.clear();
    }
}

/// Test-only override for [`VERIFY_WINDOW`]: lets a test drive the production
/// implementation with a deliberately small verification subwindow, so a
/// transfer window many times larger than the verification chunk can be
/// exercised without needing a many-thousand-object fixture.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static VERIFY_WINDOW_OVERRIDE: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Scoped override: `verify_window()` reflects `size` until the
    /// returned guard drops, then restores the enclosing override.
    ///
    /// # Panics
    /// Panics if `size` is zero.
    pub fn with_verify_window(size: usize) -> VerifyWindowGuard {
        assert!(size > 0, "verification window must be nonzero");
        VerifyWindowGuard {
            previous: VERIFY_WINDOW_OVERRIDE.with(|c| c.replace(Some(size))),
            thread_bound: std::marker::PhantomData,
        }
    }

    /// Restore the enclosing override on the thread that installed it.
    ///
    /// ```compile_fail
    /// let guard = gat_io::cache_object_test_support::with_verify_window(4);
    /// std::thread::spawn(move || drop(guard));
    /// ```
    #[must_use]
    pub struct VerifyWindowGuard {
        previous: Option<usize>,
        thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
    }

    impl Drop for VerifyWindowGuard {
        fn drop(&mut self) {
            VERIFY_WINDOW_OVERRIDE.with(|c| c.set(self.previous));
        }
    }

    pub fn verify_window_override() -> Option<usize> {
        VERIFY_WINDOW_OVERRIDE.with(Cell::get)
    }

    thread_local! {
        static MEMO_HIGH_WATER: Cell<usize> = const { Cell::new(0) };
    }

    /// Record the current size of
    /// [`CacheClient`](super::CacheClient)'s operation-local verification
    /// memo, tracking the high-water mark so a test can assert the memo
    /// never silently grows to retain the whole operation's verification
    /// state.
    pub fn record_memo_size(size: usize) {
        MEMO_HIGH_WATER.with(|c| c.set(c.get().max(size)));
    }

    pub fn memo_high_water() -> usize {
        MEMO_HIGH_WATER.with(Cell::get)
    }

    /// Reset the high-water mark back to zero so a test that runs more
    /// than one sync in sequence (e.g. an initial ordinary sync to
    /// establish a clean starting state, followed by the `--rematerialize`
    /// run actually under test) can measure only the later run's memo
    /// growth, unaffected by an earlier run's retained memo size.
    pub fn reset_memo_high_water() {
        MEMO_HIGH_WATER.with(|c| c.set(0));
    }
}

/// The verification chunk size actually used by the windowed verifiers:
/// [`VERIFY_WINDOW`] in production, or a test's injected override.
#[allow(
    clippy::missing_const_for_fn,
    reason = "Test builds read a thread-local override, so this shared definition cannot be const"
)]
fn verify_window_size() -> usize {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(size) = test_support::verify_window_override() {
        return size;
    }
    VERIFY_WINDOW
}

/// An object whose size and content identity were established together.
/// This records a verification observation; later external changes can still
/// make opening or reading the object fail.
///
/// The physical cache path is intentionally opaque so higher layers can move
/// this capability into worker tasks without taking ownership of cache layout.
#[derive(Clone)]
pub struct VerifiedCacheObject {
    path: Arc<PathBuf>,
    size: u64,
}

impl VerifiedCacheObject {
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Opens this object for streaming with the size that was verified.
    pub fn open(self) -> std::result::Result<CacheObjectReader, CacheObjectOpenError> {
        match File::open(self.path.as_ref()) {
            Ok(file) => Ok(CacheObjectReader {
                file,
                size: self.size,
                position: 0,
            }),
            Err(source) => Err(CacheObjectOpenError {
                path: self.path,
                source,
            }),
        }
    }
}

/// Verification with a usable source present exactly when the object is valid.
pub enum VerifiedCacheEntry {
    /// The caller stopped a search before the working copies were exhausted.
    Deferred,
    Missing,
    Corrupt,
    Valid(VerifiedCacheObject),
}

/// Failure to open an opaque cache object.
#[derive(Debug, thiserror::Error)]
#[error("could not open the cached object `{}`", path.display())]
pub struct CacheObjectOpenError {
    path: Arc<PathBuf>,
    #[source]
    source: std::io::Error,
}

impl CacheObjectOpenError {
    #[must_use]
    pub fn io_kind(&self) -> std::io::ErrorKind {
        self.source.kind()
    }
}

/// Owned, worker-safe reader for one cache object.
#[derive(Debug)]
pub struct CacheObjectReader {
    file: File,
    size: u64,
    position: u64,
}

impl CacheObjectReader {
    pub fn read_small(&mut self, limit: usize) -> std::io::Result<Vec<u8>> {
        let size = usize::try_from(self.size)
            .ok()
            .filter(|size| *size <= limit)
            .ok_or_else(|| std::io::Error::other("cache source exceeds small-object limit"))?;
        let mut bytes = vec![0; size];
        self.read_exact(&mut bytes)?;
        if self.read(&mut [0])? != 0 {
            return Err(std::io::Error::other(
                "cache source changed after verification",
            ));
        }
        Ok(bytes)
    }

    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Reads at most one local transfer chunk; never waits for remote I/O.
    /// A byte past the observed size is returned so the caller can reject
    /// growth before sending it.
    pub fn read_chunk(&mut self) -> std::io::Result<Vec<u8>> {
        let remaining = self.size.saturating_sub(self.position);
        if remaining == 0 {
            let mut probe = [0];
            let count = self.read(&mut probe)?;
            return Ok(probe[..count].to_vec());
        }

        let capacity = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(crate::TRANSFER_CHUNK_SIZE);
        let mut bytes = vec![0; capacity];
        let mut filled = 0;
        // A short read alone is not EOF. Keep full transport chunks so a
        // small slice cannot hold a full local allocation inside multipart
        // buffering. Only a source that shrank can leave this buffer partial.
        while filled < capacity {
            let count = self.read(&mut bytes[filled..])?;
            if count == 0 {
                break;
            }
            filled += count;
        }
        if filled < capacity {
            return Ok(bytes[..filled].to_vec());
        }
        Ok(bytes)
    }
}

impl Read for CacheObjectReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = read_uninterrupted(&mut self.file, buf)?;
        self.position += count as u64;
        Ok(count)
    }
}

/// The higher-level, operation-scoped verified-object cache API: callers
/// name the exact oids whose identity they need verified,
/// and this owns the `SQLite` lifecycle and access plan behind one
/// operation session -- a single `CacheState` proof index plus an
/// operation-local memo -- rather than opening `cache.sqlite3` inside
/// per-object or parallel loops.
///
/// Coordinators that hand filesystem work to a worker split it into
/// [`prepare_verification`](Self::prepare_verification) and
/// [`commit_verified_objects`](Self::commit_verified_objects).
/// [`prepare_fresh_verification`](Self::prepare_fresh_verification) and
/// [`commit_fresh_verification`](Self::commit_fresh_verification) are the
/// memo-free counterparts for duplicate-free input.
pub struct CacheClient {
    root: Arc<crate::cache::root::CacheRootInner>,
    pub(crate) worktree_proofs: std::cell::RefCell<crate::worktree::WorktreeProofs>,
    /// Operation-wide, including recovery during a transfer before checkout.
    pub(crate) published: std::cell::RefCell<RecoveryHistory>,
    // A partial checkout can have many missing files but only a handful
    // of usable sources. Keep negative evidence bounded to one operation.
    pub(crate) matches: std::cell::RefCell<crate::oid_filter::OidFilter<{ 1 << 19 }>>,
    /// Only failed speculative writes survive the checkout window. New
    /// candidates for these objects need a matching digest before staging.
    pub(crate) rejected_staging: std::cell::RefCell<HashSet<Oid>>,
    // Unset only while storage is absent. A failed open is retained as a
    // disabled CacheState so failures are not retried per object or batch.
    index: std::cell::OnceCell<CacheState>,
    verification_generation: std::cell::RefCell<VerificationGeneration>,
    memo: std::cell::RefCell<std::collections::HashMap<Oid, CacheObservation>>,
}

/// Both verification tickets and worktree probes belong to one client
/// and expire when its view of the cache changes.
#[derive(Clone, Default)]
pub(crate) struct VerificationGeneration(Arc<()>);

impl VerificationGeneration {
    pub(crate) fn is_current(&self, cache: &CacheClient) -> bool {
        Arc::ptr_eq(&self.0, &cache.verification_generation.borrow().0)
    }
}

/// Objects supplied in an earlier window. A possible hit requires a
/// file hash, so the history can be bounded even on a full rebuild.
pub(crate) type RecoveryHistory = crate::oid_filter::OidFilter<{ 1 << 20 }>;

/// One lazy check per distinct add candidate. A known checkout only needs
/// a presence check. Adopting another checkout requires a verified object.
pub(crate) struct ReuseChecks<'a> {
    objects_dir: &'a Path,
    presence: crate::CachePresence,
    checks: HashMap<Oid, ReuseCheck>,
    // Staging a new or changed file can reveal an OID outside the plan.
    other_publications: Mutex<HashSet<Oid>>,
}

#[derive(Default)]
struct ReuseCheck {
    probe: ReuseProbe,
    shared: bool,
    result: Mutex<ReuseResult>,
}

#[derive(Default)]
enum ReuseProbe {
    #[default]
    Presence,
    Verify(Option<StatProof>),
}

#[derive(Default)]
struct ReuseResult {
    state: ReuseState,
    proof: Option<CachePublication>,
}

#[derive(Default)]
enum ReuseState {
    #[default]
    Unchecked,
    /// Another worker is verifying the cache or staging a missing object.
    Pending,
    Existing,
    /// A staged file claimed this OID, possibly before the first probe.
    Claimed,
}

impl ReuseCheck {
    fn result(&self) -> std::sync::MutexGuard<'_, ReuseResult> {
        self.result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A pending match still needs another worker's verification or publication
/// to finish before the coordinator can accept it.
#[derive(Clone, Copy)]
pub(crate) enum CacheReuse {
    Existing,
    Pending,
}

impl ReuseChecks<'_> {
    /// A new or edited file can supply a different path's object. Leave
    /// those publications private until sibling validation is durable.
    pub(crate) fn waits_for_validation(&self, expected: Option<Oid>, actual: Oid) -> bool {
        self.checks.get(&actual).is_some_and(|check| {
            (check.shared || expected != Some(actual))
                && !matches!(check.result().state, ReuseState::Claimed)
        })
    }

    /// Elect one publisher per digest without holding a lock across I/O.
    /// If that worker fails the whole batch fails. Siblings can discard
    /// their duplicate staging files without waiting on the rename.
    pub(crate) fn prepare_once(
        &self,
        object: super::object::HashedObject,
        defer: bool,
    ) -> Result<Option<LocalPublication>> {
        let oid = object.oid();
        if let Some(check) = self.checks.get(&oid) {
            // Announce the publication before the object becomes visible.
            // A sibling must never mistake it for a warm cache hit.
            let mut result = check.result();
            if matches!(result.state, ReuseState::Claimed) {
                return Ok(None);
            }
            result.state = ReuseState::Claimed;
        } else {
            let mut other = self
                .other_publications
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !other.insert(oid) {
                return Ok(None);
            }
        }
        object.finalize(self.objects_dir)?.prepare(defer).map(Some)
    }

    /// Only consulted for planned candidates after all workers succeeded.
    pub(crate) fn claimed(&self, oid: &Oid) -> bool {
        matches!(self.checks[oid].result().state, ReuseState::Claimed)
    }

    /// Probe metadata only. A different length goes straight to ingestion.
    /// One worker claims a missing object and siblings check their own bytes.
    /// A failed probe matters only if the working file proves to be a match.
    pub(crate) fn should_hash(&self, oid: &Oid, size: Option<u64>) -> bool {
        let check = &self.checks[oid];
        let mut result = check.result();
        if !matches!(result.state, ReuseState::Unchecked) {
            return true;
        }
        let Ok(cached) = self.presence.regular_size(oid) else {
            return true;
        };
        if cached.is_none() {
            result.state = ReuseState::Pending;
        } else if matches!(check.probe, ReuseProbe::Presence) {
            result.state = ReuseState::Existing;
        }
        cached.is_some_and(|length| size.is_none_or(|size| size == length))
    }

    /// Only the first miss goes straight to ingestion. Never block a Rayon
    /// worker on another worker's potentially parallel cache hash. Siblings
    /// verify their files independently and resolve pending matches after
    /// the parallel pass.
    pub(crate) fn check(&self, oid: &Oid) -> Result<Option<CacheReuse>> {
        let check = &self.checks[oid];
        let mut result = check.result();
        match result.state {
            ReuseState::Existing => return Ok(Some(CacheReuse::Existing)),
            ReuseState::Pending | ReuseState::Claimed => return Ok(Some(CacheReuse::Pending)),
            ReuseState::Unchecked => {}
        }
        result.state = ReuseState::Pending;
        let reusable = match &check.probe {
            ReuseProbe::Presence => self.presence.inspect_regular(oid)?,
            ReuseProbe::Verify(prior) => {
                // A parallel hash can itself use this Rayon pool.
                drop(result);
                let (reusable, proof) = self.verify_for_reuse(oid, prior.as_ref())?;
                result = check.result();
                result.proof = proof;
                if matches!(result.state, ReuseState::Claimed) {
                    return Ok(Some(CacheReuse::Pending));
                }
                reusable
            }
        };
        if reusable {
            result.state = ReuseState::Existing;
        }
        Ok(reusable.then_some(CacheReuse::Existing))
    }

    fn verify_for_reuse(
        &self,
        oid: &Oid,
        prior: Option<&StatProof>,
    ) -> Result<(bool, Option<CachePublication>)> {
        let proof = match super::proof::verify_object_fs(self.objects_dir, oid, prior) {
            Ok((CacheObservation::Valid { .. }, proof)) => return Ok((true, proof)),
            Ok((CacheObservation::Missing, proof)) => return Ok((false, proof)),
            Ok((CacheObservation::Corrupt, proof)) => proof,
            Err(error) if error.is_unreadable_source() => Some(CachePublication::remove(*oid)),
            Err(error) => return Err(error),
        };
        // A matching working file can replace a damaged or unreadable
        // regular object. Never replace a symlink, directory or special file.
        self.presence.inspect_regular(oid)?;
        Ok((false, proof))
    }

    /// One proof write for the whole add window. Receipts from every
    /// successful publication supersede earlier corruption observations,
    /// even if a later file or checkpoint failed.
    pub(crate) fn finish(self, cache: &CacheClient, published: Vec<CachePublication>) {
        let mut receipts: Vec<_> = self
            .checks
            .into_values()
            .filter_map(|check| {
                check
                    .result
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .proof
            })
            .collect();
        if receipts.is_empty() {
            cache.record_publications(&published);
        } else {
            let observations = receipts.len();
            receipts.extend(published);
            cache.record_updates(&receipts, observations);
        }
    }
}

/// Owned cache-verification work prepared by the coordinator.
///
/// The object paths and prior proofs remain opaque to higher layers. This
/// value is safe to move into a blocking worker because it contains no cache
/// client, proof database connection, or operation-scoped memo state.
pub struct PreparedCacheVerification {
    ticket: CompletedCacheVerification,
    pending: Vec<(Oid, ObjectCheck)>,
}

enum ObjectCheck {
    Confirmed(CacheObservation),
    Inspect {
        path: PathBuf,
        prior: Option<StatProof>,
    },
}

impl ObjectCheck {
    fn verify(self, oid: Oid) -> std::result::Result<VerificationResult, CacheVerificationFailure> {
        let (observation, publication) = match self {
            Self::Confirmed(observation) => (observation, None),
            Self::Inspect { path, prior } => {
                super::proof::verify_object_path_fs(&path, &oid, prior.as_ref())
                    .map_err(|source| CacheVerificationFailure::Inspect { oid, source })?
            }
        };
        Ok(VerificationResult {
            oid,
            observation: Some(observation),
            publication,
        })
    }
}

/// Completed filesystem verification awaiting coordinator-side memo and
/// proof-database commit.
pub struct CompletedCacheVerification {
    generation: VerificationGeneration,
    writer: crate::CacheWriter,
    oids: Vec<Oid>,
    known: std::collections::HashMap<Oid, CacheObservation>,
    results: Vec<VerificationResult>,
    recovery: Option<Box<RecoveryBatch>>,
}

struct VerificationResult {
    oid: Oid,
    // A withdrawn search has no final observation to memoize. An earlier
    // request for this object may still arrive from another remote.
    observation: Option<CacheObservation>,
    publication: Option<CachePublication>,
}

/// Recovery already inspected this regular leaf. Reuse its observation
/// only when supported by a matching, persisted content proof.
fn verified_probe(
    prior: Option<&StatProof>,
    observed: Option<StatProof>,
) -> Option<CacheObservation> {
    let stat = observed?;
    (check_stat(prior, Some(stat)) == StatCheck::Proven)
        .then_some(CacheObservation::Valid { size: stat.size })
}

/// A worker failure attributed to the object and the operation that failed.
#[derive(Debug, thiserror::Error)]
pub enum CacheVerificationFailure {
    #[error("could not verify cached object {oid}")]
    Inspect { oid: Oid, source: CacheError },
    #[error("could not restore cached object {oid}")]
    Recover { oid: Oid, source: CacheError },
}

impl CacheVerificationFailure {
    #[must_use]
    pub const fn oid(&self) -> Oid {
        match self {
            Self::Inspect { oid, .. } | Self::Recover { oid, .. } => *oid,
        }
    }

    #[must_use]
    pub fn into_source(self) -> CacheError {
        match self {
            Self::Inspect { source, .. } | Self::Recover { source, .. } => source,
        }
    }
}

impl CompletedCacheVerification {
    /// After an earlier failure, withdraw only searches with no remaining
    /// caller. Completed publications still reach the coordinator.
    pub fn retain_recovery(&mut self, mut needed: impl FnMut(&Oid) -> bool) {
        let mut retain = |result: &mut VerificationResult| {
            if result.observation == Some(CacheObservation::Missing) && !needed(&result.oid) {
                result.observation = None;
                return false;
            }
            true
        };
        if let Some(batch) = &mut self.recovery {
            batch.retain(|slot| retain(&mut self.results[slot]));
        } else {
            self.results.retain_mut(retain);
        }
    }

    /// Resolve fresh cache misses against the selected working files. The
    /// coordinator prepares one page, then the same worker pipeline that
    /// verified the cache can read it. Memoized misses already exhausted
    /// their sources, and remote hits never reach this step.
    pub fn prepare_recovery(
        mut self,
        sources: &mut crate::RecoverySources<'_>,
        mut representative: impl FnMut(&Oid) -> Option<gat_core::lexical_path::GatPath>,
    ) -> std::result::Result<ControlFlow<Self, PreparedCacheVerification>, CacheVerificationFailure>
    {
        let mut batch = if let Some(batch) = self.recovery.take() {
            batch
        } else {
            let mut missing = self
                .results
                .iter()
                .enumerate()
                .filter_map(|(slot, result)| {
                    (result.observation == Some(CacheObservation::Missing))
                        .then_some((slot, result.oid))
                })
                .peekable();
            if missing.peek().is_none() || !sources.may_have_sources() {
                return Ok(ControlFlow::Break(self));
            }
            Box::new(RecoveryBatch::transfer(
                sources,
                missing.map(|(slot, oid)| (slot, oid, representative(&oid))),
            ))
        };
        let ready = batch.prepare(sources, |_, _| true).map_err(|failure| {
            CacheVerificationFailure::Recover {
                oid: failure.oid,
                source: failure.source,
            }
        })?;
        if !ready {
            return Ok(ControlFlow::Break(self));
        }
        self.recovery = Some(batch);
        Ok(ControlFlow::Continue(PreparedCacheVerification {
            ticket: self,
            pending: Vec::new(),
        }))
    }
}

type FreshResult = Result<(ObjectVerification, Option<CachePublication>)>;

fn verify_fresh_object(
    objects_dir: &Path,
    oid: &Oid,
    prior: Option<&StatProof>,
    probe: Option<StatProof>,
) -> FreshResult {
    let (observation, publication) = match verified_probe(prior, probe) {
        Some(valid) => (valid, None),
        None => crate::cache::proof::verify_object_fs(objects_dir, oid, prior)?,
    };
    Ok((observation.status(), publication))
}

/// Owned verification work that neither reads nor fills the operation memo.
/// Like [`PreparedCacheVerification`], it can move to a worker.
pub struct PreparedFreshVerification {
    root: Arc<crate::cache::root::CacheRootInner>,
    oids: Vec<Oid>,
    priors: HashMap<Oid, StatProof>,
}

/// Finished filesystem verification awaiting
/// [`CacheClient::commit_fresh_verification`].
pub struct FreshVerification {
    oids: Vec<Oid>,
    results: Vec<FreshResult>,
}

impl PreparedFreshVerification {
    /// Verifies every object in parallel. `on_hit` receives the input index
    /// of each valid object from its worker as soon as it is known. Once
    /// `is_cancelled`, no further object is read, and the batch ends before
    /// the first object left out.
    #[must_use]
    pub fn verify(
        self,
        on_hit: impl Fn(usize) + Sync,
        is_cancelled: impl Fn() -> bool + Sync,
    ) -> FreshVerification {
        let results: Vec<Option<FreshResult>> = self
            .oids
            .par_iter()
            .enumerate()
            .map(|(index, oid)| {
                if is_cancelled() {
                    return None;
                }
                let result =
                    verify_fresh_object(&self.root.objects_dir, oid, self.priors.get(oid), None);
                if matches!(result, Ok((ObjectVerification::Valid, _))) {
                    on_hit(index);
                }
                Some(result)
            })
            .collect();
        FreshVerification {
            oids: self.oids,
            results: results.into_iter().map_while(|result| result).collect(),
        }
    }
}

impl PreparedCacheVerification {
    /// Runs only filesystem work. The owned preparation can cross a worker
    /// boundary without capturing a cache or repository database connection.
    pub fn verify(
        self,
    ) -> std::result::Result<CompletedCacheVerification, CacheVerificationFailure> {
        let Self {
            mut ticket,
            pending,
        } = self;
        if let Some(batch) = &mut ticket.recovery {
            for (slot, result) in batch.run(Some(&ticket.writer), None, |_| {}) {
                let entry = &mut ticket.results[slot];
                let Some(file) = result.map_err(|source| CacheVerificationFailure::Recover {
                    oid: entry.oid,
                    source,
                })?
                else {
                    continue;
                };
                entry.observation = Some(CacheObservation::Valid { size: file.size });
                entry.publication = file.publication;
            }
        } else {
            ticket.results = pending
                .into_par_iter()
                .map(|(oid, check)| check.verify(oid))
                .collect::<std::result::Result<_, _>>()?;
        }
        Ok(ticket)
    }
}

impl CacheClient {
    /// Open an isolated cache client for tests. Production operations reuse
    /// the client opened through their cache session. An unavailable proof
    /// index falls back to hashing.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn open(objects_dir: PathBuf) -> Self {
        Self::open_shared(Arc::new(crate::cache::root::CacheRootInner::new(
            objects_dir,
            None,
        )))
    }

    pub(crate) fn open_shared(root: Arc<crate::cache::root::CacheRootInner>) -> Self {
        let client = Self::deferred(root);
        let _ = client.index();
        client
    }

    pub(super) fn preview(root: Arc<crate::cache::root::CacheRootInner>) -> Self {
        let index = CacheState::open_without_writing(&root.objects_dir);
        let client = Self::deferred(root);
        let _ = client.index.set(index);
        client
    }

    pub(super) fn deferred(root: Arc<crate::cache::root::CacheRootInner>) -> Self {
        Self {
            root,
            worktree_proofs: std::cell::RefCell::default(),
            published: std::cell::RefCell::default(),
            matches: std::cell::RefCell::default(),
            rejected_staging: std::cell::RefCell::default(),
            index: std::cell::OnceCell::new(),
            verification_generation: std::cell::RefCell::default(),
            memo: std::cell::RefCell::new(std::collections::HashMap::new()),
        }
    }

    fn index(&self) -> Option<&CacheState> {
        if let Some(index) = self.index.get() {
            return Some(index);
        }
        match self.root.prepare_existing_directory() {
            Ok(Some(directory)) => Some(
                self.index
                    .get_or_init(|| CacheState::open_prepared(&directory)),
            ),
            // A writer may create the directory later in this same session.
            // Defer opening so its first publications can persist their proofs.
            Ok(None) => None,
            Err(_) => Some(self.index.get_or_init(CacheState::disabled)),
        }
    }

    /// The shared proof index, for test-only fault injection
    /// (`break_for_test`) that simulates the proof DB failing mid-session.
    /// Production callers publishing proof deltas go through
    /// [`Self::record_publications`] instead, which also invalidates this
    /// session's verification memo for the affected oids.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn break_database_for_test(&self) {
        if let Some(index) = self.index() {
            index.break_for_test();
        }
    }

    pub(crate) fn writer(&self) -> crate::CacheWriter {
        crate::CacheWriter::new(Arc::clone(&self.root))
    }

    pub(crate) fn presence(&self) -> crate::CachePresence {
        crate::CachePresence::new(Arc::clone(&self.root))
    }

    pub(crate) fn generation(&self) -> VerificationGeneration {
        self.verification_generation.borrow().clone()
    }

    /// Fetch proofs only for objects whose identity needs to be established.
    /// Reuse of a warm batch does not open the proof database.
    pub(crate) fn prepare_reuse(
        &self,
        candidates: impl Iterator<Item = (Oid, Option<Oid>)>,
    ) -> ReuseChecks<'_> {
        let mut checks = HashMap::<_, ReuseCheck>::with_capacity(candidates.size_hint().0);
        let mut verify = Vec::new();
        for (oid, previous) in candidates {
            let check = checks
                .entry(oid)
                .and_modify(|check| check.shared = true)
                .or_default();
            if previous != Some(oid) && matches!(check.probe, ReuseProbe::Presence) {
                check.probe = ReuseProbe::Verify(None);
                verify.push(oid);
            }
        }
        for (oid, proof) in self.priors(&verify) {
            checks.entry(oid).or_default().probe = ReuseProbe::Verify(Some(proof));
        }
        ReuseChecks {
            objects_dir: self.objects_dir(),
            presence: self.presence(),
            checks,
            other_publications: Mutex::default(),
        }
    }

    fn priors(&self, oids: &[Oid]) -> HashMap<Oid, StatProof> {
        if oids.is_empty() {
            return HashMap::new();
        }
        self.index()
            .and_then(|index| index.exact_many(oids).ok())
            .unwrap_or_default()
    }

    /// One observation at the start of validation catches a wholly evicted
    /// cache without checking every object during a warm sync.
    #[must_use]
    pub fn object_namespace_missing(&self) -> bool {
        matches!(
            super::object::object_namespace_dir(self.objects_dir()).try_exists(),
            Ok(false)
        )
    }

    /// The directory this cache's objects are fanned out under -- used by
    /// working-tree validation to compute the exact on-disk path a
    /// `cache.materialization_strategy = symlink` materialization must point at (see
    /// `WorktreeValidation::verify_files`), without giving broader
    /// access to cache internals.
    pub(crate) fn objects_dir(&self) -> &Path {
        &self.root.objects_dir
    }

    /// Forget any memoized [`ObjectVerification`] this session holds for
    /// `oids`: a [`CachePublication`] fundamentally
    /// changes ground truth for that oid (its bytes were just replaced,
    /// e.g. by repair), so an operation-long memo entry recorded *before*
    /// that change would otherwise keep answering with the stale verdict
    /// for the rest of the operation. Called from
    /// [`Self::record_publications`] rather than requiring every applying
    /// phase to remember to invalidate the memo itself.
    fn forget_memo(&self, oids: impl Iterator<Item = Oid>) {
        let mut memo = self.memo.borrow_mut();
        let mut invalidated = false;
        for oid in oids {
            invalidated = true;
            memo.remove(&oid);
        }
        if invalidated {
            self.verification_generation
                .replace(VerificationGeneration::default());
        }
    }

    /// Records freshly produced [`CachePublication`]s in this session's
    /// shared proof index, without failing the caller.
    ///
    /// The memoized verification status of the affected oids is forgotten
    /// first, so a later verification in the same operation
    /// re-derives it from the updated ground truth. Proof rows only accelerate
    /// later verification: every publication's filesystem change has already
    /// happened, so a failed proof write costs at most a later re-hash and
    /// must not turn a successful publication into a failure.
    pub fn record_publications(&self, receipts: &[CachePublication]) {
        self.record_updates(receipts, 0);
    }

    // Add batches verification observations ahead of publications in one
    // commit. Only the latter can have made a missing object available.
    fn record_updates(&self, receipts: &[CachePublication], observations: usize) {
        if receipts.is_empty() {
            return;
        }
        let mut published = self.published.borrow_mut();
        for receipt in &receipts[observations..] {
            published.insert(&receipt.oid());
        }
        self.forget_memo(receipts.iter().map(CachePublication::oid));
        if let Err(_unpersisted_proofs) = self.persist_proofs(receipts) {
            // Tolerated by contract; see above.
        }
    }

    // Verification has already updated the memo, whereas publication must
    // invalidate it first. Share only persistence, including its empty fast path.
    fn persist_proofs(
        &self,
        receipts: &[CachePublication],
    ) -> std::result::Result<(), CacheStateError> {
        if receipts.is_empty() {
            return Ok(());
        }
        if let Some(index) = self.index() {
            index.apply_many(receipts)?;
        }
        Ok(())
    }

    /// Remove proof rows so that later verification must hash the objects.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn remove_proofs(&self, oids: &[Oid]) -> std::result::Result<(), super::CacheProofError> {
        self.forget_memo(oids.iter().copied());
        if let Some(index) = self.index() {
            index.remove_many(oids)?;
        }
        Ok(())
    }

    /// Prepare one bounded verification batch on the coordinator thread.
    ///
    /// Memo inspection and the set-based proof lookup happen here. A proof
    /// database failure degrades to absent priors so the worker hashes the
    /// affected objects instead.
    pub fn prepare_verification(&self, oids: &[Oid]) -> PreparedCacheVerification {
        self.prepare_with_probes(oids, |_| None)
    }

    fn prepare_with_probes(
        &self,
        oids: &[Oid],
        probe: impl Fn(&Oid) -> Option<StatProof>,
    ) -> PreparedCacheVerification {
        let mut known = std::collections::HashMap::new();
        let mut pending_oids = Vec::new();
        {
            let memo = self.memo.borrow();
            let mut seen = std::collections::HashSet::new();
            for oid in oids {
                if let Some(observation) = memo.get(oid).copied() {
                    #[cfg(any(test, feature = "test-support"))]
                    crate::cache::proof::test_support::record_memo_hit();
                    known.insert(*oid, observation);
                } else if seen.insert(*oid) {
                    pending_oids.push(*oid);
                }
            }
        }

        let mut priors = self.priors(&pending_oids);
        #[cfg(any(test, feature = "test-support"))]
        for _ in &pending_oids {
            crate::cache::proof::test_support::record_fs_verification();
        }
        let pending = pending_oids
            .into_iter()
            .map(|oid| {
                let prior = priors.remove(&oid);
                let check = match verified_probe(prior.as_ref(), probe(&oid)) {
                    Some(valid) => ObjectCheck::Confirmed(valid),
                    None => ObjectCheck::Inspect {
                        path: cache_path_oid(&self.root.objects_dir, &oid),
                        prior,
                    },
                };
                (oid, check)
            })
            .collect();

        PreparedCacheVerification {
            ticket: CompletedCacheVerification {
                generation: self.generation(),
                oids: oids.to_vec(),
                known,
                results: Vec::new(),
                writer: self.writer(),
                recovery: None,
            },
            pending,
        }
    }

    /// Commit a completed verification batch on the coordinator thread,
    /// returning sources with their verified sizes in input order.
    ///
    /// Fresh statuses enter the operation memo before proof deltas are
    /// persisted. Proof persistence remains best-effort because it is only
    /// an accelerator for later verification. Tickets from another client or
    /// predating invalidation are verified again against this client's state;
    /// filesystem failures from that verification are returned to the caller.
    pub fn commit_verified_objects(
        &self,
        completed: CompletedCacheVerification,
    ) -> std::result::Result<Vec<VerifiedCacheEntry>, CacheVerificationFailure> {
        self.commit_verification_with(completed, |oid, observation| match observation {
            None => VerifiedCacheEntry::Deferred,
            Some(CacheObservation::Missing) => VerifiedCacheEntry::Missing,
            Some(CacheObservation::Corrupt) => VerifiedCacheEntry::Corrupt,
            Some(CacheObservation::Valid { size }) => {
                VerifiedCacheEntry::Valid(VerifiedCacheObject {
                    path: Arc::new(cache_path_oid(&self.root.objects_dir, oid)),
                    size,
                })
            }
        })
    }

    fn commit_verification(
        &self,
        completed: CompletedCacheVerification,
    ) -> std::result::Result<Vec<ObjectVerification>, CacheVerificationFailure> {
        self.commit_verification_with(completed, |_, observation| {
            observation.map_or(ObjectVerification::Missing, CacheObservation::status)
        })
    }

    fn commit_verification_with<T>(
        &self,
        completed: CompletedCacheVerification,
        project: impl Fn(&Oid, Option<CacheObservation>) -> T,
    ) -> std::result::Result<Vec<T>, CacheVerificationFailure> {
        // Foreign or invalidated tickets are observations of another state.
        // Re-prepare only on this cold path; ordinary batches need one pointer check.
        let completed = if completed.generation.is_current(self) {
            completed
        } else {
            self.prepare_verification(&completed.oids).verify()?
        };
        let CompletedCacheVerification {
            generation: _,
            writer: _,
            recovery: _,
            oids,
            mut known,
            results,
        } = completed;
        let mut deltas = Vec::new();
        let mut memo = self.memo.borrow_mut();
        // A ticket already owns its hits. Eviction while workers were
        // running cannot change the results of that ticket. An oversized
        // direct request uses its own table for projection only.
        let fresh = if results.len() > MEMO_LIMIT {
            &mut known
        } else {
            make_room(&mut memo, results.len());
            &mut *memo
        };
        for result in results {
            if let Some(observation) = result.observation {
                fresh.insert(result.oid, observation);
            }
            deltas.extend(result.publication);
        }
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_memo_size(memo.len());
        // Read captured hits before the shared memo, preserving input
        // order even for repeated and concurrently prepared OIDs.
        let statuses = oids
            .iter()
            .map(|oid| {
                let observation = known.get(oid).copied().or_else(|| memo.get(oid).copied());
                project(oid, observation)
            })
            .collect();
        drop(memo);
        let _ = self.persist_proofs(&deltas);
        Ok(statuses)
    }

    /// Verify `oids` in bounded windows, invoking `on_window` with each
    /// window's oids and aligned statuses immediately after that window's
    /// set-based proof lookup, parallel filesystem verification, and
    /// set-based proof persist -- before the next window is touched. This
    /// bounds both the status buffer and the memo of recent observations.
    fn verify_memoized<E: From<CacheError>>(
        &self,
        oids: &[Oid],
        probe: impl Fn(&Oid) -> Option<StatProof>,
        mut on_window: impl FnMut(&[Oid], &[ObjectVerification]) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        for window in oids.chunks(verify_window_size()) {
            let prepared = self.prepare_with_probes(window, &probe);
            let completed = prepared
                .verify()
                .map_err(CacheVerificationFailure::into_source)?;
            let statuses = self
                .commit_verification(completed)
                .map_err(CacheVerificationFailure::into_source)?;
            on_window(window, &statuses)?;
        }
        Ok(())
    }

    /// Prepares memo-free verification of `oids`, which the caller has
    /// deduplicated, for a worker. A failed proof lookup degrades to hashing.
    pub fn prepare_fresh_verification(&self, oids: Vec<Oid>) -> PreparedFreshVerification {
        #[cfg(any(test, feature = "test-support"))]
        for _ in &oids {
            crate::cache::proof::test_support::record_fs_verification();
        }
        PreparedFreshVerification {
            root: Arc::clone(&self.root),
            priors: self.priors(&oids),
            oids,
        }
    }

    /// Persists the proofs of a finished batch. Returns the statuses of its
    /// verified prefix, and any failure of the object right after it.
    pub fn commit_fresh_verification(
        &self,
        completed: FreshVerification,
    ) -> (Vec<ObjectVerification>, Result<()>) {
        self.commit_fresh(&completed.oids, completed.results)
    }

    fn commit_fresh(
        &self,
        oids: &[Oid],
        results: Vec<FreshResult>,
    ) -> (Vec<ObjectVerification>, Result<()>) {
        let mut statuses = Vec::with_capacity(results.len());
        let mut deltas = Vec::new();
        let result = results.into_iter().try_for_each(|result| {
            let (status, delta) = result?;
            statuses.push(status);
            deltas.extend(delta);
            Ok(())
        });
        // Best-effort: proofs only accelerate later verification.
        let _ = self.persist_proofs(&deltas);
        // A fresh observation supersedes any status memoized earlier in the
        // operation, such as an object another clone sharing the cache has
        // stored since.
        let stale: Vec<Oid> = {
            let memo = self.memo.borrow();
            oids.iter()
                .zip(&statuses)
                .filter(|(oid, status)| memo.get(oid).is_some_and(|memo| memo.status() != **status))
                .map(|(oid, _)| *oid)
                .collect()
        };
        self.forget_memo(stale.into_iter());
        (statuses, result)
    }

    fn verify_fresh<E: From<CacheError>>(
        &self,
        oids: &[Oid],
        probe: impl Fn(&Oid) -> Option<StatProof> + Sync,
        mut on_window: impl FnMut(&[Oid], &[ObjectVerification]) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        // The debug-only check spans the whole input, so duplicates in
        // different windows are caught too.
        #[cfg(debug_assertions)]
        let mut seen: std::collections::HashSet<Oid> =
            std::collections::HashSet::with_capacity(oids.len());

        let window_size = verify_window_size();
        for window in oids.chunks(window_size) {
            #[cfg(debug_assertions)]
            {
                let unique = window.iter().all(|oid| seen.insert(*oid));
                debug_assert!(
                    unique,
                    "unmemoized verification requires globally deduplicated oids"
                );
            }

            // A failed bulk proof lookup degrades to "no known priors"
            // for this window rather than aborting verification, same
            // reasoning as `prepare_verification`.
            let priors = self.priors(window);
            #[cfg(any(test, feature = "test-support"))]
            for _ in window {
                crate::cache::proof::test_support::record_fs_verification();
            }
            // Filesystem verification runs in parallel and never touches
            // `self.memo`, since this caller's oids each appear in at most
            // one window and so gain nothing from memoizing.
            let objects_dir: &Path = &self.root.objects_dir;
            let results = window
                .par_iter()
                .map(|oid| verify_fresh_object(objects_dir, oid, priors.get(oid), probe(oid)))
                .collect();
            let (statuses, result) = self.commit_fresh(window, results);
            let window = &window[..statuses.len()];
            if !window.is_empty() {
                on_window(window, &statuses)?;
            }
            result?;
        }
        Ok(())
    }

    /// Checkout has already deduplicated the objects in this window. A
    /// rematerialization visits every selected file, so keep its observations
    /// local to this window even when a prior window saw the same object.
    pub(crate) fn verify_checkout(
        &self,
        oids: &[Oid],
        rematerialize: bool,
        probe: impl Fn(&Oid) -> Option<StatProof> + Sync,
    ) -> Result<Vec<ObjectVerification>> {
        // A missing namespace proves absence for this entire window. Do
        // not memoize it. A recovery or transfer can populate the cache
        // before the next window, even through a different client.
        if oids.len() > 1 && self.memo.borrow().is_empty() && self.object_namespace_missing() {
            return Ok(vec![ObjectVerification::Missing; oids.len()]);
        }
        let mut statuses = Vec::with_capacity(oids.len());
        let collect = |_: &[Oid], window: &[ObjectVerification]| -> Result<()> {
            statuses.extend_from_slice(window);
            Ok(())
        };
        if rematerialize {
            self.verify_fresh(oids, probe, collect)?;
        } else {
            self.verify_memoized(oids, probe, collect)?;
        }
        Ok(statuses)
    }

    /// Verify exactly `oids`, returning a status per input position.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn verify_many(&self, oids: &[Oid]) -> Result<Vec<ObjectVerification>> {
        let mut result = Vec::with_capacity(oids.len());
        self.verify_memoized(
            oids,
            |_| None,
            |_, statuses| -> Result<()> {
                result.extend_from_slice(statuses);
                Ok(())
            },
        )?;
        Ok(result)
    }

    /// Verify one object, reusing a recent observation of this session.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn verify(&self, oid: &Oid) -> Result<ObjectVerification> {
        self.verify_many(std::slice::from_ref(oid))
            .map(|statuses| statuses[0])
    }

    #[cfg(test)]
    pub(crate) fn verified_object(&self, oid: &Oid) -> VerifiedCacheObject {
        let completed = self.prepare_verification(&[*oid]).verify().unwrap();
        match self.commit_verified_objects(completed).unwrap().pop() {
            Some(VerifiedCacheEntry::Valid(object)) => object,
            _ => panic!("the fixture must hold valid bytes for {oid}"),
        }
    }

    #[cfg(test)]
    pub(crate) fn memoized_size(&self, oid: &Oid) -> Option<u64> {
        match self.memo.borrow().get(oid) {
            Some(CacheObservation::Valid { size }) => Some(*size),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::object::{
        hash_file_call_count, ingest, object_namespace_dir, with_exclusive_hash_file_call_count,
    };
    use std::io::Cursor;

    #[test]
    fn upload_chunks_bound_allocations_and_observe_growth_from_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("source");
        for size in [0, 7, crate::TRANSFER_CHUNK_SIZE + 3] {
            let payload = vec![42; size];
            std::fs::write(&path, &payload).unwrap();
            let mut reader = CacheObjectReader {
                file: File::open(&path).unwrap(),
                size: size as u64,
                position: 0,
            };
            let mut actual = Vec::new();
            loop {
                let chunk = reader.read_chunk().unwrap();
                assert_eq!(
                    chunk.capacity(),
                    (size - actual.len()).min(crate::TRANSFER_CHUNK_SIZE)
                );
                if chunk.is_empty() {
                    break;
                }
                actual.extend(chunk);
            }
            assert_eq!(actual, payload);
        }
        std::fs::write(&path, b"grown").unwrap();
        let mut reader = CacheObjectReader {
            file: File::open(&path).unwrap(),
            size: 0,
            position: 0,
        };
        assert_eq!(reader.read_chunk().unwrap(), b"g");

        let mut reader = CacheObjectReader {
            file: File::open(&path).unwrap(),
            size: crate::TRANSFER_CHUNK_SIZE as u64,
            position: 0,
        };
        let short = reader.read_chunk().unwrap();
        assert_eq!(short, b"grown");
        assert_eq!(short.capacity(), short.len());
    }

    #[test]
    fn verification_window_override_restores_nested_and_unwound_scopes() {
        assert_eq!(verify_window_size(), VERIFY_WINDOW);
        {
            let _outer = test_support::with_verify_window(7);
            {
                let _inner = test_support::with_verify_window(3);
                assert_eq!(verify_window_size(), 3);
            }
            assert_eq!(verify_window_size(), 7);
            let panic = std::panic::catch_unwind(|| {
                let _inner = test_support::with_verify_window(2);
                panic!("unwind the inner scope");
            });
            assert!(panic.is_err());
            assert_eq!(verify_window_size(), 7);
            assert!(std::panic::catch_unwind(|| test_support::with_verify_window(0)).is_err());
            assert_eq!(verify_window_size(), 7);
        }
        assert_eq!(verify_window_size(), VERIFY_WINDOW);
    }

    #[test]
    fn an_absent_namespace_does_not_hide_publication_between_checkout_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let cache = root.open_client();
        let bytes = b"first publication";
        let hit = Oid::from_bytes(*blake3::hash(bytes).as_bytes());
        let miss = Oid::from_bytes([7; 32]);
        let oids = [hit, miss, hit];
        let absent = cache
            .verify_checkout(&oids, false, |_| panic!("unexpected lookup"))
            .unwrap();
        assert_eq!(absent, [ObjectVerification::Missing; 3]);
        assert!(cache.memo.borrow().is_empty());
        assert_eq!(root.writer().ingest(&bytes[..]).unwrap().0.oid, hit);
        assert_eq!(
            cache.verify_checkout(&oids, false, |_| None).unwrap(),
            [
                ObjectVerification::Valid,
                ObjectVerification::Missing,
                ObjectVerification::Valid,
            ]
        );
    }

    #[test]
    fn memo_eviction_keeps_the_results_of_concurrent_tickets_in_input_order() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let cache = root.open_client();
        let hit = root.writer().ingest(&b"hit"[..]).unwrap().0.oid;
        let miss = Oid::from_bytes([7; 32]);
        assert_eq!(cache.verify(&hit).unwrap(), ObjectVerification::Valid);
        let ticket = cache
            .prepare_verification(&[hit, miss, hit])
            .verify()
            .unwrap();
        let missing: Vec<_> = (0..=MEMO_LIMIT)
            .map(|n| Oid::from_bytes(*blake3::hash(&n.to_le_bytes()).as_bytes()))
            .collect();
        test_support::reset_memo_high_water();
        cache
            .verify_memoized(
                &missing,
                |_| None,
                |_, statuses| -> Result<()> {
                    assert!(statuses.iter().all(|s| *s == ObjectVerification::Missing));
                    Ok(())
                },
            )
            .unwrap();
        assert!(test_support::memo_high_water() <= MEMO_LIMIT);
        assert!(cache.memoized_size(&hit).is_none());
        let entries = cache.commit_verified_objects(ticket).unwrap();
        assert!(matches!(entries.as_slice(),
            [VerifiedCacheEntry::Valid(a), VerifiedCacheEntry::Missing, VerifiedCacheEntry::Valid(b)]
            if a.size() == 3 && b.size() == 3));
        assert_eq!(cache.verify(&hit).unwrap(), ObjectVerification::Valid);
    }

    #[test]
    fn committed_sources_carry_sizes_for_fresh_and_memoized_objects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let cache = root.open_client();
        let empty = root.writer().ingest(&b""[..]).unwrap().0.oid;
        let content = root.writer().ingest(&b"payload"[..]).unwrap().0.oid;
        let missing = Oid::from_bytes([7; 32]);
        let corrupt = Oid::from_bytes([8; 32]);
        let path = cache_path_oid(cache.objects_dir(), &corrupt);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"wrong content").unwrap();
        cache.verify(&empty).unwrap();
        for _ in 0..2 {
            let completed = cache
                .prepare_verification(&[content, empty, missing, corrupt, content])
                .verify()
                .unwrap();
            let mut entries = cache
                .commit_verified_objects(completed)
                .unwrap()
                .into_iter();
            for expected in [b"payload".as_slice(), b"".as_slice()] {
                let VerifiedCacheEntry::Valid(source) = entries.next().unwrap() else {
                    panic!("valid bytes must return a verified source");
                };
                assert_eq!(source.size(), expected.len() as u64);
                let mut reader = source.open().unwrap();
                assert_eq!(reader.read_small(32).unwrap(), expected);
            }
            assert!(matches!(entries.next(), Some(VerifiedCacheEntry::Missing)));
            assert!(matches!(entries.next(), Some(VerifiedCacheEntry::Corrupt)));
            assert!(
                matches!(entries.next(), Some(VerifiedCacheEntry::Valid(source)) if source.size() == 7)
            );
            assert!(entries.next().is_none());
        }
    }

    #[test]
    fn opaque_cache_object_opens_with_exact_size_and_bytes() {
        fn assert_send_static<T: Send + 'static>() {}

        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let payload = b"opaque upload source";
        let ingested = ingest(&objects_dir, Cursor::new(payload)).unwrap();
        let cache = CacheClient::open(objects_dir);

        let mut reader = cache.verified_object(&ingested.oid).open().unwrap();
        assert_send_static::<VerifiedCacheObject>();
        assert_send_static::<CacheObjectReader>();
        assert_eq!(reader.size(), payload.len() as u64);
        let mut actual = Vec::new();
        reader.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, payload);
    }

    #[test]
    fn opaque_cache_object_reports_missing_open_without_exposing_its_path() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join("objects");
        let oid = ingest(&objects_dir, Cursor::new(b"swept")).unwrap().oid;
        let object = CacheClient::open(objects_dir.clone()).verified_object(&oid);
        std::fs::remove_file(cache_path_oid(&objects_dir, &oid)).unwrap();

        let error = object.open().unwrap_err();
        assert_eq!(error.io_kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn verified_source_carries_size_for_cold_and_warm_proofs() {
        let tmp = tempfile::tempdir().unwrap();
        let objects = tmp.path().join("objects");
        let ingested = ingest(&objects, Cursor::new(b"source bytes")).unwrap();
        for _ in 0..2 {
            let cache = CacheClient::open(objects.clone());
            assert_eq!(
                cache.verify(&ingested.oid).unwrap(),
                ObjectVerification::Valid
            );
            assert_eq!(cache.memoized_size(&ingested.oid), Some(12));
            assert_eq!(
                cache.verified_object(&ingested.oid).open().unwrap().size(),
                12
            );
        }
    }

    /// Structural (not wall-clock) assertions for the operation-scoped
    /// [`CacheClient`] proof access plan: each proves a shape
    /// property -- one DB open, set-based lookups, duplicate-free/memoized
    /// verification, presence-only stays hash/proof-free -- that a plain
    /// input/output equivalence test cannot catch regressing.
    mod object_cache_structural {
        use super::*;
        use crate::cache::proof::fixture::CacheFixture;
        use crate::cache::proof::test_support;
        use gat_core::oid::Oid;

        /// Publishes `bytes` at their content-addressed cache path
        /// directly, bypassing [`ingest`] entirely -- delegates to the
        /// shared [`CacheFixture::publish_cold`] rather than
        /// duplicating its bypass-`ingest` rationale here; see that
        /// method's doc comment for exactly why going through the real
        /// `ingest` would race.
        fn write_object(objects_dir: &Path, bytes: &[u8]) -> Oid {
            CacheFixture::new(objects_dir).publish_cold(bytes)
        }

        /// Writes `count` distinct objects in parallel (each ingest
        /// durably fsyncs its own temp file, the dominant cost of
        /// seeding a large object set) and returns their oids in index
        /// order.
        fn write_objects(objects_dir: &Path, count: usize) -> Vec<Oid> {
            (0..count)
                .into_par_iter()
                .map(|i| write_object(objects_dir, format!("obj-{i}").as_bytes()))
                .collect()
        }

        #[test]
        fn fresh_batches_report_hits_from_workers_and_return_ordered_statuses() {
            use std::sync::Mutex;

            let tmp = tempfile::tempdir().unwrap();
            let cache = CacheClient::open(tmp.path().to_owned());
            let mut oids = write_objects(tmp.path(), 3);
            oids.insert(1, Oid::from_bytes([7; 32]));
            let hits = Mutex::new(Vec::new());
            let completed = cache
                .prepare_fresh_verification(oids.clone())
                .verify(|index| hits.lock().unwrap().push(index), || false);
            let mut hits = hits.into_inner().unwrap();
            hits.sort_unstable();
            assert_eq!(hits, [0, 2, 3]);
            let (statuses, result) = cache.commit_fresh_verification(completed);
            result.unwrap();
            assert_eq!(
                statuses,
                [
                    ObjectVerification::Valid,
                    ObjectVerification::Missing,
                    ObjectVerification::Valid,
                    ObjectVerification::Valid,
                ]
            );

            let cancelled = cache
                .prepare_fresh_verification(oids)
                .verify(|_| panic!("a cancelled batch reads nothing"), || true);
            let (statuses, result) = cache.commit_fresh_verification(cancelled);
            result.unwrap();
            assert!(statuses.is_empty());
        }

        #[test]
        fn valid_size_survives_cold_warm_and_unavailable_proofs_in_both_verifiers() {
            for staged in [false, true] {
                for proof_state in ["cold", "warm", "unavailable"] {
                    let tmp = tempfile::tempdir().unwrap();
                    let objects_dir = tmp.path().join("objects");
                    let oid = write_object(&objects_dir, b"payload");
                    if proof_state == "warm" {
                        CacheClient::open(objects_dir.clone()).verify(&oid).unwrap();
                    }
                    let cache = CacheClient::open(objects_dir);
                    if proof_state == "unavailable" {
                        cache.break_database_for_test();
                    }
                    assert_eq!(cache.memoized_size(&oid), None);
                    let status = if staged {
                        let completed = cache.prepare_verification(&[oid, oid]).verify().unwrap();
                        assert_eq!(cache.memoized_size(&oid), None);
                        let statuses = cache.commit_verification(completed).unwrap();
                        assert_eq!(statuses.len(), 2);
                        assert_eq!(statuses[0], statuses[1]);
                        statuses[0]
                    } else {
                        cache.verify(&oid).unwrap()
                    };
                    assert_eq!(status, ObjectVerification::Valid);
                    assert_eq!(cache.memoized_size(&oid), Some(7));
                    let before = test_support::snapshot();
                    assert_eq!(cache.verify(&oid).unwrap(), ObjectVerification::Valid);
                    assert_eq!(cache.memoized_size(&oid), Some(7));
                    assert_eq!(
                        test_support::snapshot().fs_verifications,
                        before.fs_verifications
                    );
                }
            }
        }

        #[test]
        fn proof_database_failure_cannot_keep_a_pre_mutation_observation() {
            for removed in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let objects_dir = tmp.path().join("objects");
                let oid = write_object(&objects_dir, b"payload");
                let cache = CacheClient::open(objects_dir.clone());
                assert_eq!(cache.verify(&oid).unwrap(), ObjectVerification::Valid);
                assert_eq!(cache.memoized_size(&oid), Some(7));
                cache.break_database_for_test();
                let object = cache_path_oid(&objects_dir, &oid);
                std::fs::remove_file(&object).unwrap();
                if removed {
                    assert!(cache.remove_proofs(&[oid]).is_err());
                } else {
                    std::fs::write(&object, b"broken").unwrap();
                    let receipts = [CachePublication::remove(oid)];
                    // The proof write that publication attempts fails here.
                    assert!(cache.persist_proofs(&receipts).is_err());
                    assert_eq!(cache.memoized_size(&oid), Some(7));
                    cache.record_publications(&receipts);
                }
                assert_eq!(cache.memoized_size(&oid), None);
                assert_eq!(
                    cache.verify(&oid).unwrap(),
                    if removed {
                        ObjectVerification::Missing
                    } else {
                        ObjectVerification::Corrupt
                    }
                );
            }
        }

        #[test]
        fn invalidation_discards_status_and_size_before_observing_missing_or_corrupt() {
            for staged in [false, true] {
                for missing in [false, true] {
                    let tmp = tempfile::tempdir().unwrap();
                    let objects_dir = tmp.path().join("objects");
                    let oid = write_object(&objects_dir, b"payload");
                    let cache = CacheClient::open(objects_dir.clone());
                    cache.verify(&oid).unwrap();
                    assert_eq!(cache.memoized_size(&oid), Some(7));
                    let path = cache_path_oid(&objects_dir, &oid);
                    std::fs::remove_file(&path).unwrap();
                    if missing {
                        cache.remove_proofs(&[oid]).unwrap();
                    } else {
                        std::fs::write(path, b"broken").unwrap();
                        cache.record_publications(&[CachePublication::remove(oid)]);
                    }
                    assert_eq!(cache.memoized_size(&oid), None);
                    let status = if staged {
                        let completed = cache.prepare_verification(&[oid]).verify().unwrap();
                        cache.commit_verification(completed).unwrap()[0]
                    } else {
                        cache.verify(&oid).unwrap()
                    };
                    assert_eq!(
                        status,
                        if missing {
                            ObjectVerification::Missing
                        } else {
                            ObjectVerification::Corrupt
                        }
                    );
                    assert_eq!(cache.memoized_size(&oid), None);
                    assert_eq!(cache.verify(&oid).unwrap(), status);
                }
            }
        }

        #[test]
        fn unmemoized_verification_preserves_existing_memo_without_retaining_new_sizes() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let retained = write_object(&objects_dir, b"retained");
            let fresh = write_object(&objects_dir, b"fresh");
            let cache = CacheClient::open(objects_dir);
            cache.verify(&retained).unwrap();
            cache
                .verify_fresh(
                    &[retained, fresh],
                    |_| None,
                    |_, statuses| -> Result<()> {
                        assert_eq!(
                            statuses,
                            &[ObjectVerification::Valid, ObjectVerification::Valid]
                        );
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(cache.memo.borrow().len(), 1);
            assert_eq!(cache.memoized_size(&retained), Some(8));
            assert_eq!(cache.memoized_size(&fresh), None);
        }

        #[test]
        fn verify_many_deduplicates_repeated_oids_to_one_verification() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"payload");
            let cache = CacheClient::open(objects_dir);

            let before = test_support::snapshot();
            let statuses = cache.verify_many(&[oid, oid, oid]).unwrap();
            let after = test_support::snapshot();

            assert_eq!(statuses.len(), 3);
            assert!(
                statuses
                    .iter()
                    .all(|s| matches!(s, ObjectVerification::Valid))
            );
            // Three requested positions collapse to one unique oid, so
            // exactly one filesystem verification runs -- not three.
            assert_eq!(after.fs_verifications - before.fs_verifications, 1);
        }

        #[test]
        fn verify_many_uses_one_set_based_lookup_not_n_point_queries() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oids: Vec<Oid> = (0..64)
                .map(|i| write_object(&objects_dir, format!("obj-{i}").as_bytes()))
                .collect();
            let cache = CacheClient::open(objects_dir);

            let before = test_support::snapshot();
            cache.verify_many(&oids).unwrap();
            let after = test_support::snapshot();

            // 64 oids, one logical request, and -- since 64 is far below the
            // SQLite bind budget -- a single physical `SELECT ... IN (...)`
            // statement, never 64 point queries.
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
        fn memoized_verification_yields_more_than_one_window_past_the_verify_window_bound() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            // More than one `window_size`, so verification must call
            // back more than once rather than internally collecting the
            // whole input before yielding a single combined result: each
            // window is fully verified/persisted and handed to
            // the caller before the next window is even looked up.
            // Exercise the production windowing logic with small real-file fixtures.
            let window_size = 8;
            let _window = crate::cache::client::test_support::with_verify_window(window_size);
            let count = window_size + 1;
            let oids = write_objects(&objects_dir, count);
            let cache = CacheClient::open(objects_dir);

            let mut window_calls = 0usize;
            let mut seen = 0usize;
            cache
                .verify_memoized(
                    &oids,
                    |_| None,
                    |window_oids, statuses| -> Result<()> {
                        window_calls += 1;
                        assert_eq!(window_oids.len(), statuses.len());
                        assert!(window_oids.len() <= window_size);
                        seen += window_oids.len();
                        assert!(
                            statuses
                                .iter()
                                .all(|s| matches!(s, ObjectVerification::Valid))
                        );
                        Ok(())
                    },
                )
                .unwrap();

            assert_eq!(window_calls, 2, "expected one callback per bounded window");
            assert_eq!(seen, count);
        }

        #[test]
        fn unmemoized_verification_observes_cache_created_by_prior_window() {
            let tmp = tempfile::tempdir().unwrap();
            let objects = tmp.path().join("objects");
            let cache = CacheClient::open(objects.clone());
            let _window = crate::cache::client::test_support::with_verify_window(2);
            let bytes = b"created between verification windows";
            let oid = Oid::from_bytes(*blake3::hash(bytes).as_bytes());
            let oids = [Oid::from_bytes([1; 32]), Oid::from_bytes([2; 32]), oid];
            let mut calls = 0;
            cache
                .verify_fresh(
                    &oids,
                    |_| None,
                    |_, statuses| -> Result<()> {
                        if calls == 0 {
                            assert_eq!(statuses, [ObjectVerification::Missing; 2]);
                            assert!(!objects.exists());
                            assert_eq!(write_object(&objects, bytes), oid);
                        } else {
                            assert_eq!(statuses, [ObjectVerification::Valid]);
                        }
                        calls += 1;
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(calls, 2);
        }

        #[test]
        fn unmemoized_namespace_type_failure_matches_single_object_verification() {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(object_namespace_dir(tmp.path()), b"not a directory").unwrap();
            let cache = CacheClient::open(tmp.path().to_path_buf());
            let oid = Oid::from_bytes([1; 32]);
            let expected = cache.verify(&oid);
            let mut observed = Vec::new();
            let result = cache.verify_fresh(
                &[oid],
                |_| None,
                |_, statuses| -> Result<()> {
                    observed.extend_from_slice(statuses);
                    Ok(())
                },
            );
            // Platforms differ in how traversal through a non-directory is
            // classified. The batch verifier must preserve the native result.
            if let Ok(status) = expected {
                result.unwrap();
                assert_eq!(observed, [status]);
            } else {
                assert!(result.is_err());
                assert!(observed.is_empty());
            }
        }

        /// An unmemoized observation replaces a stale memoized status, such
        /// as an object stored by another clone after it was seen missing.
        #[test]
        fn unmemoized_verification_replaces_a_stale_memoized_status() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"late");
            let object = crate::cache::object::cache_path_oid(&objects_dir, &oid);
            let mut permissions = std::fs::metadata(&object).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            std::fs::set_permissions(&object, permissions).unwrap();
            std::fs::remove_file(&object).unwrap();
            let cache = CacheClient::open(objects_dir.clone());
            assert_eq!(cache.verify(&oid).unwrap(), ObjectVerification::Missing);

            write_object(&objects_dir, b"late");
            cache
                .verify_fresh(
                    &[oid],
                    |_| None,
                    |_, statuses| -> Result<()> {
                        assert_eq!(statuses, [ObjectVerification::Valid]);
                        Ok(())
                    },
                )
                .unwrap();

            assert_eq!(cache.verify(&oid).unwrap(), ObjectVerification::Valid);
        }

        #[test]
        fn unmemoized_verification_does_not_retain_verification_state_past_its_own_window() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            // More than one `window_size`, and every oid is distinct
            // (already globally deduplicated, matching how `push`/`fetch`
            // call this), so nothing here can ever benefit from
            // cross-window memoization.
            // Exercise the production windowing logic with small real-file fixtures.
            let window_size = 8;
            let _window = crate::cache::client::test_support::with_verify_window(window_size);
            let count = window_size + 1;
            let oids = write_objects(&objects_dir, count);
            let cache = CacheClient::open(objects_dir);

            let mut max_memo_len = 0usize;
            cache
                .verify_fresh(
                    &oids,
                    |_| None,
                    |window_oids, statuses| -> Result<()> {
                        assert_eq!(window_oids.len(), statuses.len());
                        // The memo must never hold more than the current
                        // window's worth of entries: earlier windows' statuses
                        // are dropped once yielded, so retained verification
                        // state stays bounded rather than growing with the
                        // full selection.
                        max_memo_len = max_memo_len.max(cache.memo.borrow().len());
                        Ok(())
                    },
                )
                .unwrap();

            assert!(
                max_memo_len <= window_size,
                "expected retained memo state to stay bounded by one window, got {max_memo_len}"
            );
            assert_eq!(
                cache.memo.borrow().len(),
                0,
                "expected no verification state to be retained once every window has been \
                 consumed"
            );
        }

        #[test]
        #[cfg(debug_assertions)]
        #[should_panic(expected = "unmemoized verification requires globally deduplicated oids")]
        fn unmemoized_verification_panics_on_a_duplicate_more_than_one_window_apart() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            // Enough distinct objects to span more than one `window_size`,
            // then repeat the very first oid at the very end -- more than
            // `window_size` elements separate the two occurrences, so a
            // dedup check scoped to only the *current* window would never
            // observe both appearances together and would miss this
            // violation entirely.
            // Exercise the production windowing logic with small real-file fixtures.
            let window_size = 8;
            let _window = crate::cache::client::test_support::with_verify_window(window_size);
            let count = window_size + 1;
            let mut oids = write_objects(&objects_dir, count);
            oids.push(oids[0]);
            let cache = CacheClient::open(objects_dir);

            let _ = cache.verify_fresh(&oids, |_| None, |_, _| -> Result<()> { Ok(()) });
        }

        #[test]
        fn a_second_verify_reuses_the_memoized_status_without_reverifying() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"payload");
            let cache = CacheClient::open(objects_dir);

            cache.verify(&oid).unwrap();
            let before = test_support::snapshot();
            cache.verify(&oid).unwrap();
            let after = test_support::snapshot();

            // The second verify is a pure memo hit: no filesystem
            // verification, no proof lookup.
            assert_eq!(after.fs_verifications - before.fs_verifications, 0);
            assert_eq!(after.memo_hits - before.memo_hits, 1);
        }

        #[test]
        fn staged_results_preserve_input_order_across_memo_hits_and_fresh_duplicates() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let known = write_object(&objects_dir, b"known");
            let fresh = write_object(&objects_dir, b"fresh bytes");
            let missing = Oid::from_bytes([0xaa; 32]);
            let cache = CacheClient::open(objects_dir);
            cache.verify(&known).unwrap();
            let completed = cache
                .prepare_verification(&[fresh, known, missing, fresh, known])
                .verify()
                .unwrap();
            assert_eq!(
                cache.commit_verification(completed).unwrap(),
                vec![
                    ObjectVerification::Valid,
                    ObjectVerification::Valid,
                    ObjectVerification::Missing,
                    ObjectVerification::Valid,
                    ObjectVerification::Valid
                ]
            );
            assert_eq!(cache.memoized_size(&known), Some(5));
            assert_eq!(cache.memoized_size(&fresh), Some(11));
            assert_eq!(cache.memoized_size(&missing), None);
        }

        #[test]
        fn staged_verification_is_worker_safe_and_reuses_committed_memo_state() {
            fn assert_send_static<T: Send + 'static>() {}

            assert_send_static::<PreparedCacheVerification>();
            assert_send_static::<CompletedCacheVerification>();

            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"staged payload");
            let cache = CacheClient::open(objects_dir);

            let before = test_support::snapshot();
            let completed = cache.prepare_verification(&[oid, oid]).verify().unwrap();
            assert_eq!(
                cache.commit_verification(completed).unwrap(),
                vec![ObjectVerification::Valid; 2]
            );
            let after_first = test_support::snapshot();
            assert_eq!(
                after_first.fs_verifications - before.fs_verifications,
                1,
                "duplicate oids in one preparation must share one filesystem verification"
            );

            let completed = cache.prepare_verification(&[oid]).verify().unwrap();
            assert_eq!(
                cache.commit_verification(completed).unwrap(),
                vec![ObjectVerification::Valid]
            );
            let after_second = test_support::snapshot();
            assert_eq!(
                after_second.fs_verifications - after_first.fs_verifications,
                0,
                "a committed staged result must be reused from the operation memo"
            );
        }

        #[test]
        fn staged_verification_falls_back_to_hashing_after_proof_database_failure() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"fallback payload");

            let hashes = with_exclusive_hash_file_call_count(move || {
                let cache = CacheClient::open(objects_dir);
                cache.break_database_for_test();
                let completed = cache.prepare_verification(&[oid]).verify().unwrap();
                assert_eq!(
                    cache.commit_verification(completed).unwrap(),
                    vec![ObjectVerification::Valid]
                );
                hash_file_call_count()
            });
            assert_eq!(hashes, 1);
        }

        #[test]
        fn a_cold_valid_object_is_hashed_at_most_once_per_verification() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"cold payload");

            let hashes = with_exclusive_hash_file_call_count(|| {
                let cache = CacheClient::open(objects_dir);
                cache.verify(&oid).unwrap();
                hash_file_call_count()
            });
            assert_eq!(hashes, 1);
        }

        #[test]
        fn a_warm_proof_avoids_hashing_entirely() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"warm payload");
            // Seed a reusable proof through a first, throwaway operation.
            CacheClient::open(objects_dir.clone()).verify(&oid).unwrap();

            // A fresh operation (empty memo) now trusts the persisted stat
            // proof and never hashes.
            let hashes = with_exclusive_hash_file_call_count(|| {
                let cache = CacheClient::open(objects_dir);
                cache.verify(&oid).unwrap();
                hash_file_call_count()
            });
            assert_eq!(hashes, 0);
        }

        #[test]
        fn cache_presence_touches_no_proof_database_or_hash() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"payload");
            let missing = Oid::from_hex(&"a".repeat(64)).unwrap();
            let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
            let root = layout.resolve_cache_root(Some(
                &gat_core::cache_location::CacheLocation::try_from_path(std::path::PathBuf::from(
                    objects_dir.as_os_str(),
                ))
                .expect("nonempty fixture cache path"),
            ));
            let presence = root.presence();

            let hashes = with_exclusive_hash_file_call_count(|| {
                let before = test_support::snapshot();
                assert!(presence.contains(&oid));
                assert!(!presence.contains(&missing));
                let after = test_support::snapshot();
                assert_eq!(
                    after.proof_lookup_requests - before.proof_lookup_requests,
                    0
                );
                assert_eq!(after.cache_db_opens - before.cache_db_opens, 0);
                hash_file_call_count()
            });
            assert_eq!(hashes, 0);
        }

        #[test]
        fn a_disabled_proof_db_still_verifies_by_falling_back_to_hashing() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"payload");
            // A directory where `cache.sqlite3` should be makes the proof DB
            // unopenable, so the accelerator is disabled -- verification must
            // still succeed by hashing, never error. Replace the DB file that
            // `write_object` just created with such a directory.
            let db = objects_dir.join("cache.sqlite3");
            let _ = std::fs::remove_file(&db);
            let _ = std::fs::remove_file(objects_dir.join("cache.sqlite3-wal"));
            let _ = std::fs::remove_file(objects_dir.join("cache.sqlite3-shm"));
            std::fs::create_dir_all(&db).unwrap();

            let cache = CacheClient::open(objects_dir);
            assert!(matches!(
                cache.verify(&oid).unwrap(),
                ObjectVerification::Valid
            ));
        }

        #[test]
        fn verify_many_degrades_to_hashing_when_the_proof_db_fails_after_opening_successfully() {
            // Unlike a DB that never opens (see above), this DB opens fine
            // -- `CacheClient::open` succeeds -- but then fails on a real
            // query once broken. `verify_many` must still succeed by
            // treating the failed bulk lookup as "no known priors" and
            // hashing, never propagating the raw SQLite error and failing
            // an otherwise-valid verification.
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"payload");
            let cache = CacheClient::open(objects_dir);
            cache.break_database_for_test();

            let statuses = cache.verify_many(&[oid]).unwrap();
            assert_eq!(statuses, vec![ObjectVerification::Valid]);
        }

        #[test]
        fn verify_degrades_when_the_proof_db_fails_after_opening_successfully() {
            let tmp = tempfile::tempdir().unwrap();
            let objects_dir = tmp.path().join("objects");
            let oid = write_object(&objects_dir, b"payload");
            let cache = CacheClient::open(objects_dir);
            cache.break_database_for_test();

            let status = cache.verify(&oid).unwrap();
            assert_eq!(status, ObjectVerification::Valid);
        }
    }
}
