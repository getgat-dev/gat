#![allow(
    clippy::future_not_send,
    reason = "Coordinator-local futures borrow the coordinator; remote work is spawned and Send"
)]
//! The streaming remote-presence coordinator behind `push` and
//! `status --remote`.
//!
//! One long-lived pipeline per operation receives obligations from the
//! selection walk and keeps at most [`crate::limits::TransferLimits::in_flight`]
//! of them admitted: a new obligation is accepted whenever the oldest ones
//! retire. Presence checks, cache verification and uploads run as spawned
//! tasks that progress independently of the walk; the coordinator collects
//! their completions and retires terminal statuses in input order.

use super::failure::{BatchFailure, LowestFailure};
use super::in_flight::InFlight;
use super::presence::{PresenceGroups, PresenceProbeError, RemotePresenceError, presence_stream};
use super::spawned::Spawned;
use super::upload::{
    ExecutedUpload, PreparedUpload, UploadError, WorkerError, execute_upload, worker_error,
};
use super::{
    RemotePresenceObligation, Routing, TransferCacheError, TransferCacheOperation, TransferServices,
};
use crate::cache_session::CacheVerificationError;
use crate::path_policy::ResolvedRemote;
use crate::remote_catalog::RemoteId;
use crate::remote_executor::RemoteExecutor;
use futures::StreamExt;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_core::progress::{ProgressActivity, ProgressHandle};
use gat_io::{
    CacheVerificationFailure, CompletedCacheVerification, RemoteClient, RemoteError,
    VerifiedCacheEntry, VerifiedCacheObject,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::ControlFlow;

const VERIFICATION_BATCH_SIZE: usize = 128;
/// A batch hashes its objects in parallel but completes only with its slowest
/// object. A few concurrent batches keep later cache misses moving behind one
/// large object while bounding queued hashing work and coordinator commits.
const MAX_ACTIVE_VERIFICATIONS: usize = 4;

/// One route-resolved object that should be published to a remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishObject {
    pub oid: Oid,
    pub representative_path: GatPath,
    pub remote: ResolvedRemote,
}

impl PublishObject {
    #[must_use]
    pub const fn new(oid: Oid, representative_path: GatPath, remote: ResolvedRemote) -> Self {
        Self {
            oid,
            representative_path,
            remote,
        }
    }
}

impl RemotePresenceObligation for PublishObject {
    fn oid(&self) -> Oid {
        self.oid
    }

    fn resolved_remote(&self) -> &ResolvedRemote {
        &self.remote
    }

    fn representative_path(&self) -> &GatPath {
        &self.representative_path
    }
}

/// The terminal result for one publication obligation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishStatus {
    AlreadyPresent,
    Uploaded,
    CacheMissing,
    CacheCorrupt,
}

/// Everything publication can fail with.
#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error(transparent)]
    Presence(#[from] RemotePresenceError),
    #[error(transparent)]
    Upload(#[from] UploadError),
}

/// Streams obligations into one publication pipeline: each object missing
/// from its remote is verified in the cache and uploaded.
///
/// [`Self::publish`] consumes the publisher and hands it back while the
/// pipeline runs. On the first failure the pipeline stops admitting, drains
/// every started request, retires every completed obligation and returns the
/// failure of the lowest input index, independent of completion order and of
/// the in-flight limit; the publisher is gone, so nothing can be admitted or
/// finished afterward. Otherwise call
/// [`Self::finish`] once the walk ends, even when the walk itself failed, so
/// an earlier object's failure takes precedence and nothing is abandoned.
pub struct Publisher<'op>(Box<Pipeline<'op, PublishObject, Publish>>);

impl<'op> Publisher<'op> {
    pub(crate) fn new(services: TransferServices<'op>, progress: ProgressHandle) -> Self {
        Self(Box::new(Pipeline::new(services, progress)))
    }

    /// Allow a current-state obligation missing on the remote and in the
    /// cache to supply its bytes from the selected working file.
    #[must_use]
    pub fn with_worktree_recovery(
        mut self,
        view: crate::DesiredView<'op>,
        selection: &'op gat_core::selection::Selection,
        eligible: impl FnMut(&GatPath) -> bool + 'op,
    ) -> Self {
        self.0.worktree =
            Some(view.recovery_sources(self.0.services.recovery_source(), selection, eligible));
        self
    }

    /// How obligations resolve to remotes in this operation.
    #[must_use]
    pub const fn routing(&self) -> Routing<'op> {
        self.0.services.routing()
    }

    /// A duplicate path shares only its own destination's transfer.
    pub fn share_path(
        mut self,
        oid: Oid,
        destination: RemoteId,
        retired: &mut impl FnMut(PublishObject, PublishStatus),
    ) -> Result<Self, PublishError> {
        self.0.share_path(oid, destination, retired)?;
        Ok(self)
    }

    /// Admits `obligation`, returning the publisher once fewer than the
    /// in-flight limit remain admitted. `retired` receives every obligation
    /// whose status is final, in input order.
    ///
    /// # Errors
    /// Returns the lowest-index failure, or cancellation, once every started
    /// request drained.
    pub fn publish(
        mut self,
        obligation: PublishObject,
        retired: &mut impl FnMut(PublishObject, PublishStatus),
    ) -> Result<Self, PublishError> {
        self.0.admit(obligation, retired)?;
        Ok(self)
    }

    /// Drains every admitted obligation.
    ///
    /// # Errors
    /// Returns the lowest-index failure, or cancellation.
    pub fn finish(
        mut self,
        retired: &mut impl FnMut(PublishObject, PublishStatus),
    ) -> Result<(), PublishError> {
        self.0.conclude(retired)
    }
}

/// Streams obligations into one presence-only pipeline that reports, in
/// input order, whether each object exists on its remote. Admission, errors
/// and finishing follow [`Publisher`].
pub struct PresenceCheck<'op, T: RemotePresenceObligation>(Box<Pipeline<'op, T, Check>>);

impl<'op, T: RemotePresenceObligation> PresenceCheck<'op, T> {
    pub(crate) fn new(services: TransferServices<'op>, progress: ProgressHandle) -> Self {
        Self(Box::new(Pipeline::new(services, progress)))
    }

    /// How obligations resolve to remotes in this operation.
    #[must_use]
    pub const fn routing(&self) -> Routing<'op> {
        self.0.services.routing()
    }

    /// Credit another selected file when its destination check succeeds.
    pub fn share_path(
        mut self,
        oid: Oid,
        destination: RemoteId,
        retired: &mut impl FnMut(T, bool),
    ) -> Result<Self, RemotePresenceError> {
        self.0.share_path(oid, destination, retired)?;
        Ok(self)
    }

    /// Admits `obligation`; `retired` receives `(obligation, present)` in
    /// input order.
    ///
    /// # Errors
    /// See [`Publisher::publish`].
    pub fn check(
        mut self,
        obligation: T,
        retired: &mut impl FnMut(T, bool),
    ) -> Result<Self, RemotePresenceError> {
        self.0.admit(obligation, retired)?;
        Ok(self)
    }

    /// Drains every admitted obligation.
    ///
    /// # Errors
    /// See [`Publisher::finish`].
    pub fn finish(mut self, retired: &mut impl FnMut(T, bool)) -> Result<(), RemotePresenceError> {
        self.0.conclude(retired)
    }
}

/// What a pipeline does beyond presence checks, as a type so each mode has
/// exactly its own statuses, errors and completions.
trait Mode: Sized {
    type Status: Copy;
    type Error: From<RemotePresenceError>;
    /// Completions of mode-specific remote work.
    type Work: Send + 'static;
    /// Uploads this mode queues behind presence checks.
    type Upload;
    const ACTIVITY: ProgressActivity;
    const PRESENT: Self::Status;
    fn cancelled() -> Self::Error;
    /// Resolves an obligation whose object its remote lacks.
    fn absent<T: RemotePresenceObligation>(pipeline: &mut Pipeline<'_, T, Self>, index: usize);
    /// Starts mode-specific work that is ready to run.
    fn start<T: RemotePresenceObligation>(pipeline: &mut Pipeline<'_, T, Self>);
    fn process<T: RemotePresenceObligation>(pipeline: &mut Pipeline<'_, T, Self>, work: Self::Work);
    fn spawn_upload<T: RemotePresenceObligation>(
        pipeline: &mut Pipeline<'_, T, Self>,
        upload: Self::Upload,
        lease: crate::remote_executor::TransferLease,
    );
}

/// An upload waiting in a remote's queue for transfer admission, with what
/// admission needs to know about it.
struct QueuedUpload<U> {
    index: usize,
    buffer_bytes: usize,
    upload: U,
}

/// Presence only: an absent object is reported missing.
struct Check;

impl Mode for Check {
    type Status = bool;
    type Error = RemotePresenceError;
    type Work = std::convert::Infallible;
    type Upload = std::convert::Infallible;
    const ACTIVITY: ProgressActivity = ProgressActivity::CheckingRemote;
    const PRESENT: bool = true;

    fn cancelled() -> RemotePresenceError {
        RemotePresenceError::Cancelled
    }

    fn absent<T: RemotePresenceObligation>(pipeline: &mut Pipeline<'_, T, Self>, index: usize) {
        pipeline.complete(index, false);
    }

    fn start<T: RemotePresenceObligation>(_: &mut Pipeline<'_, T, Self>) {}

    fn process<T: RemotePresenceObligation>(_: &mut Pipeline<'_, T, Self>, work: Self::Work) {
        match work {}
    }

    fn spawn_upload<T: RemotePresenceObligation>(
        _: &mut Pipeline<'_, T, Self>,
        upload: Self::Upload,
        _: crate::remote_executor::TransferLease,
    ) {
        match upload {}
    }
}

/// Publication: an absent object is verified in the cache and uploaded.
struct Publish;

enum PublishWork {
    Upload(ExecutedUpload),
    Verification {
        oids: Vec<Oid>,
        result: Result<CompletedCacheVerification, CacheVerificationError>,
    },
}

impl Mode for Publish {
    type Status = PublishStatus;
    type Error = PublishError;
    type Work = PublishWork;
    type Upload = PreparedUpload;
    const ACTIVITY: ProgressActivity = ProgressActivity::Working;
    const PRESENT: PublishStatus = PublishStatus::AlreadyPresent;

    fn cancelled() -> PublishError {
        PublishError::Upload(UploadError::Cancelled)
    }

    fn absent<T: RemotePresenceObligation>(pipeline: &mut Pipeline<'_, T, Self>, index: usize) {
        let oid = pipeline.state.in_flight.get(index).oid();
        pipeline.state.register_verification(oid, index);
    }

    /// Starts every verification batch a free slot allows. Nothing in this
    /// pipeline invalidates the cache memo, so concurrent batches commit
    /// against the generation they were prepared from.
    fn start<T: RemotePresenceObligation>(pipeline: &mut Pipeline<'_, T, Self>) {
        while let Some(oids) = pipeline.state.start_verification_batch() {
            let prepared = pipeline
                .services
                .cache_session
                .prepare_verification(pipeline.services.cache_root, &oids);
            pipeline.start_verification(oids, prepared);
        }
    }

    fn spawn_upload<T: RemotePresenceObligation>(
        pipeline: &mut Pipeline<'_, T, Self>,
        upload: PreparedUpload,
        lease: crate::remote_executor::TransferLease,
    ) {
        let executor = pipeline.services.remote_executor.clone();
        pipeline.spawned.spawn(async move {
            let upload = {
                let _lease = lease;
                execute_upload(&executor, upload).await
            };
            RemoteCompletion::Work(PublishWork::Upload(upload))
        });
    }

    fn process<T: RemotePresenceObligation>(
        pipeline: &mut Pipeline<'_, T, Self>,
        work: PublishWork,
    ) {
        match work {
            PublishWork::Upload(ExecutedUpload {
                result_index: index,
                result,
            }) => match result {
                Ok(()) => pipeline.complete(index, PublishStatus::Uploaded),
                Err(source) => {
                    let error = worker_error(
                        pipeline.services.remotes_catalog,
                        pipeline.services.policy,
                        pipeline.state.in_flight.get(index),
                        source,
                    );
                    pipeline
                        .state
                        .record_error(index, PublishError::Upload(error));
                }
            },
            PublishWork::Verification { oids, result } => {
                // A recovery page keeps its verification slot. Slow working
                // files cannot block progress on other batches or uploads.
                let result = match (result, &mut pipeline.worktree) {
                    (Ok(ticket), Some(sources)) => {
                        match pipeline.state.prepare_recovery(ticket, sources) {
                            Ok(ControlFlow::Continue(page)) => {
                                pipeline.start_verification(oids, page);
                                return;
                            }
                            Ok(ControlFlow::Break(complete)) => Ok(complete),
                            Err(error) => Err(error.into()),
                        }
                    }
                    (result, _) => result,
                };
                pipeline.state.finish_verification_batch();
                let result = result.and_then(|completed| {
                    pipeline
                        .services
                        .cache_session
                        .commit_verification(pipeline.services.cache_root, completed)
                });
                match result {
                    Ok(verified) => pipeline.apply_verified_batch(oids, verified),
                    // The attribution every coordinator shares. Earlier
                    // obligations keep running, so a persistent failure ends
                    // up at the lowest affected index whatever the batch.
                    Err(source) => match BatchFailure::of(oids.len(), source.oid()) {
                        BatchFailure::RetrySingly => pipeline.state.retry_singly(oids),
                        BatchFailure::Object(oid) => {
                            pipeline.verification_failed(oid, oids, source);
                        }
                        BatchFailure::Only => {
                            pipeline.verification_failed(oids[0], oids, source);
                        }
                    },
                }
            }
        }
    }
}

/// A verification always has at least one interested obligation. Most OIDs
/// have only one, so keep that index inline without allocating a vector.
struct WaitingObligations {
    first: usize,
    additional: Vec<usize>,
}

impl WaitingObligations {
    const fn new(first: usize) -> Self {
        Self {
            first,
            additional: Vec::new(),
        }
    }
    fn push(&mut self, index: usize) {
        self.additional.push(index);
    }
    fn iter(&self) -> impl Iterator<Item = &usize> {
        std::iter::once(&self.first).chain(self.additional.iter())
    }
    fn minimum(&self) -> usize {
        self.additional.iter().copied().fold(self.first, usize::min)
    }

    fn needed_before(&self, frontier: usize) -> bool {
        self.iter().any(|&index| index < frontier)
    }
}

/// An admitted job owns both its queued payload and its lifetime-bound permit.
#[allow(
    clippy::large_enum_variant,
    reason = "One transient admitted job is consumed immediately; boxing would allocate per upload"
)]
enum AdmittedWork<U> {
    Presence {
        remote: RemoteId,
        index: usize,
        lease: crate::remote_executor::PresenceLease,
    },
    Upload {
        upload: U,
        lease: crate::remote_executor::TransferLease,
    },
}

enum RemoteCompletion<W> {
    Presence {
        index: usize,
        result: Result<bool, PresenceProbeError>,
    },
    Work(W),
}

struct RemoteQueues<U> {
    presence: VecDeque<usize>,
    uploads: VecDeque<QueuedUpload<U>>,
    last_admitted: Option<QueueKind>,
}

impl<U> Default for RemoteQueues<U> {
    fn default() -> Self {
        Self {
            presence: VecDeque::new(),
            uploads: VecDeque::new(),
            last_admitted: None,
        }
    }
}

impl<U> RemoteQueues<U> {
    fn is_empty(&self) -> bool {
        self.presence.is_empty() && self.uploads.is_empty()
    }

    /// Alternates work classes when both are queued. An empty class admits
    /// nothing, so the other class then uses all available capacity.
    const fn admission_order(&self) -> [QueueKind; 2] {
        match self.last_admitted {
            Some(QueueKind::Presence) => [QueueKind::Upload, QueueKind::Presence],
            Some(QueueKind::Upload) | None => [QueueKind::Presence, QueueKind::Upload],
        }
    }
}

/// Coordinator state, independent of the services it drives. Every
/// collection is bounded by the admitted obligations, except the per-remote
/// queues, of which there is one per remote seen.
struct PipelineState<T, M: Mode> {
    in_flight: InFlight<T, M::Status>,
    queues: Vec<(RemoteId, RemoteQueues<M::Upload>)>,
    positions: BTreeMap<RemoteId, usize>,
    scheduled: BTreeSet<usize>,
    pruned_waiters: Vec<RemoteId>,
    next_remote: usize,
    /// Running cache verifications by OID. A resolved verification leaves
    /// the map; a later obligation for the same OID reuses the cache
    /// session's memoized result instead.
    verification: BTreeMap<Oid, WaitingObligations>,
    pending_verification: VecDeque<Oid>,
    /// OIDs of a batch that failed without naming its object, verified
    /// again one at a time before any other batch.
    single_verification: VecDeque<Oid>,
    active_verifications: usize,
    /// Admitted presence entries waiting to share a physical probe batch.
    presence_groups: PresenceGroups,
    error: LowestFailure<M::Error>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueKind {
    Presence,
    Upload,
}

impl<T, M: Mode> Default for PipelineState<T, M> {
    fn default() -> Self {
        Self {
            in_flight: InFlight::default(),
            queues: Vec::new(),
            positions: BTreeMap::new(),
            scheduled: BTreeSet::new(),
            pruned_waiters: Vec::new(),
            next_remote: 0,
            verification: BTreeMap::new(),
            pending_verification: VecDeque::new(),
            single_verification: VecDeque::new(),
            active_verifications: 0,
            presence_groups: PresenceGroups::default(),
            error: LowestFailure::default(),
        }
    }
}

impl<T, M: Mode> PipelineState<T, M> {
    /// Drops buffered presence entries and uploads that will never start, so
    /// their remotes keep no admission place after the pipeline ends.
    fn abandon_queued_work(&mut self) {
        self.presence_groups.clear_buffered();
        for (id, queue) in &mut self.queues {
            if !queue.uploads.is_empty() {
                queue.uploads.clear();
                self.pruned_waiters.push(*id);
            }
        }
    }
}

impl<T: RemotePresenceObligation, M: Mode> PipelineState<T, M> {
    /// Queues the presence check of the admitted obligation at `index`.
    /// Remotes keep their first-seen position in the admission rotation.
    fn queue_presence(&mut self, index: usize) {
        let id = self.in_flight.get(index).resolved_remote().id();
        let position = *self.positions.entry(id).or_insert_with(|| {
            self.queues.push((id, RemoteQueues::default()));
            self.queues.len() - 1
        });
        self.queues[position].1.presence.push_back(index);
        self.scheduled.insert(position);
    }

    fn register_verification(&mut self, oid: Oid, index: usize) {
        // An already started probe may finish after an earlier failure.
        if self.error.excludes(index) {
            return;
        }
        match self.verification.entry(oid) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(WaitingObligations::new(index));
                self.pending_verification.push_back(oid);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => entry.get_mut().push(index),
        }
    }

    fn resolve_verification(&mut self, oid: Oid) -> WaitingObligations {
        self.verification
            .remove(&oid)
            .expect("completed verification has waiting obligations")
    }

    fn record_error(&mut self, index: usize, error: M::Error) {
        if self.error.record(index, error) {
            // Only a newly earlier failure changes eligibility. Do not rescan
            // every queue on every successful admission.
            self.presence_groups.retain_before(index);
            let verification = &mut self.verification;
            self.pending_verification
                .retain(|oid| Self::keep_eligible(verification, *oid, index));
            self.single_verification
                .retain(|oid| Self::keep_eligible(verification, *oid, index));
            self.scheduled.retain(|position| {
                let (id, queue) = &mut self.queues[*position];
                queue.presence.retain(|pending| *pending < index);
                let had_uploads = !queue.uploads.is_empty();
                queue.uploads.retain(|pending| pending.index < index);
                if had_uploads && queue.uploads.is_empty() {
                    self.pruned_waiters.push(*id);
                }
                !queue.is_empty()
            });
        }
    }

    /// Starts the next bounded batch of still-eligible OIDs, if a verification
    /// slot is free. Batches are disjoint because each OID is queued once.
    fn start_verification_batch(&mut self) -> Option<Vec<Oid>> {
        if self.active_verifications == MAX_ACTIVE_VERIFICATIONS {
            return None;
        }
        if let Some(oid) = self.single_verification.pop_front() {
            self.active_verifications += 1;
            return Some(vec![oid]);
        }
        if self.pending_verification.is_empty() {
            return None;
        }
        self.active_verifications += 1;
        Some(
            self.pending_verification
                .drain(..self.pending_verification.len().min(VERIFICATION_BATCH_SIZE))
                .collect(),
        )
    }

    const fn finish_verification_batch(&mut self) {
        self.active_verifications -= 1;
    }

    fn verification_error_index(&self, oids: &[Oid]) -> usize {
        oids.iter()
            .filter_map(|oid| self.verification.get(oid).map(WaitingObligations::minimum))
            .min()
            .expect("a verification batch has at least one waiting obligation")
    }

    /// Queues a failed batch's OIDs for verification one at a time, lowest
    /// waiting obligation first within the batch, so the first single that
    /// fails lets the frontier drop the rest of the pass.
    fn retry_singly(&mut self, oids: Vec<Oid>) {
        let frontier = self.error.frontier().unwrap_or(usize::MAX);
        let verification = &mut self.verification;
        let mut retries = oids;
        retries.retain(|oid| Self::keep_eligible(verification, *oid, frontier));
        retries.sort_by_key(|oid| verification[oid].minimum());
        self.single_verification.extend(retries);
    }

    fn retry_earlier_verification(&mut self, oids: Vec<Oid>) {
        // A failed batch has no committed results. Its earlier obligations
        // must resolve before the final semantic error can be selected.
        // A different batch may already have failed at an earlier index.
        let frontier = self
            .error
            .frontier()
            .expect("verification failure recorded");
        let verification = &mut self.verification;
        self.pending_verification.extend(
            oids.into_iter()
                .filter(|oid| Self::keep_eligible(verification, *oid, frontier)),
        );
    }

    /// Whether `oid` still has an obligation before `frontier`. An OID that
    /// leaves the pending queue unverified also leaves the map, so a later
    /// obligation for it, possibly an earlier index, registers it afresh
    /// instead of joining a verification that never runs.
    fn keep_eligible(
        verification: &mut BTreeMap<Oid, WaitingObligations>,
        oid: Oid,
        frontier: usize,
    ) -> bool {
        let eligible = verification
            .get(&oid)
            .is_some_and(|waiting| waiting.needed_before(frontier));
        if !eligible {
            verification.remove(&oid);
        }
        eligible
    }

    fn next_admissible_work(
        &mut self,
        executor: &RemoteExecutor,
    ) -> Option<AdmittedWork<M::Upload>> {
        if executor.is_cancelled() {
            return None;
        }
        let positions = self
            .scheduled
            .range(self.next_remote..)
            .chain(self.scheduled.range(..self.next_remote));
        for &position in positions {
            let (id, queue) = &mut self.queues[position];
            for kind in queue.admission_order() {
                let work = match kind {
                    QueueKind::Presence => queue.presence.front().copied().and_then(|index| {
                        let lease = executor.try_presence(*id)?;
                        queue.presence.pop_front();
                        Some(AdmittedWork::Presence {
                            remote: *id,
                            index,
                            lease,
                        })
                    }),
                    QueueKind::Upload => queue
                        .uploads
                        .front()
                        .map(|pending| pending.buffer_bytes)
                        .and_then(|bytes| {
                            let lease = executor.try_transfer(*id, bytes)?;
                            Some(AdmittedWork::Upload {
                                upload: queue.uploads.pop_front().unwrap().upload,
                                lease,
                            })
                        }),
                };
                if let Some(work) = work {
                    self.next_remote = position + 1;
                    queue.last_admitted = Some(kind);
                    if queue.is_empty() {
                        self.scheduled.remove(&position);
                    }
                    return Some(work);
                }
            }
        }
        None
    }
}

impl<W: Send + 'static> Spawned<RemoteCompletion<W>> {
    fn spawn_presence(
        &mut self,
        executor: &RemoteExecutor,
        client: &RemoteClient,
        entries: Vec<super::presence::AdmittedPresence>,
    ) {
        self.spawn_stream(
            presence_stream(executor.clone(), client.clone(), entries)
                .map(|(index, result)| RemoteCompletion::Presence { index, result }),
        );
    }
}

/// One operation's long-lived presence pipeline: the services it drives,
/// the clients of remotes opened so far, and every spawned request.
struct Pipeline<'op, T: RemotePresenceObligation, M: Mode> {
    services: TransferServices<'op>,
    clients: BTreeMap<RemoteId, RemoteClient>,
    state: PipelineState<T, M>,
    spawned: Spawned<RemoteCompletion<M::Work>>,
    worktree: Option<gat_io::RecoverySources<'op>>,
    progress: ProgressHandle,
}

impl<'op, T: RemotePresenceObligation, M: Mode> Pipeline<'op, T, M> {
    fn new(services: TransferServices<'op>, progress: ProgressHandle) -> Self {
        Self {
            services,
            clients: BTreeMap::new(),
            state: PipelineState::default(),
            spawned: Spawned::default(),
            worktree: None,
            progress,
        }
    }

    fn share_path(
        &mut self,
        oid: Oid,
        destination: RemoteId,
        retired: &mut impl FnMut(T, M::Status),
    ) -> Result<(), M::Error> {
        self.state.in_flight.share(&self.progress, |object| {
            object.oid() == oid && object.resolved_remote().id() == destination
        });
        let inflight = &self.state.in_flight;
        if inflight.len() > inflight.keep(self.services.limits.transfer.in_flight) {
            return self.make_room(retired);
        }
        Ok(())
    }

    fn admit(
        &mut self,
        obligation: T,
        retired: &mut impl FnMut(T, M::Status),
    ) -> Result<(), M::Error> {
        let index = self.state.in_flight.admit(obligation);
        if index == 0 {
            self.progress.set_activity(M::ACTIVITY);
        }
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_admission(self.state.in_flight.len());
        match self.open_remote(index) {
            Ok(()) => self.state.queue_presence(index),
            Err(error) => self.state.record_error(index, error.into()),
        }
        self.make_room(retired)
    }

    fn make_room(&mut self, retired: &mut impl FnMut(T, M::Status)) -> Result<(), M::Error> {
        let keep = self
            .state
            .in_flight
            .keep(self.services.limits.transfer.in_flight);
        self.advance(retired, keep);
        if self.stopping() {
            self.drain(retired);
            return Err(self.stopped(retired));
        }
        Ok(())
    }

    /// Validates the obligation's remote and opens its client on first use,
    /// attributing a failure to the obligation that needed it. Opening runs
    /// on the coordinator: a readiness check blocks on the runtime.
    fn open_remote(&mut self, index: usize) -> Result<(), RemotePresenceError> {
        let obligation = self.state.in_flight.get(index);
        let remote = obligation.resolved_remote();
        self.services.validate_remote(remote)?;
        let std::collections::btree_map::Entry::Vacant(entry) = self.clients.entry(remote.id())
        else {
            return Ok(());
        };
        let client = self
            .services
            .open_remote(remote.id(), &self.progress)
            .map_err(|source| {
                RemotePresenceError::remote_open(
                    self.services.remotes_catalog,
                    self.services.policy,
                    obligation,
                    source,
                )
            })?;
        entry.insert(client);
        Ok(())
    }

    fn stopping(&self) -> bool {
        self.state.error.is_set() || self.services.remote_executor.is_cancelled()
    }

    /// Reports what a drained, stopping pipeline completed, including work
    /// behind the failed obligation, and returns why it stopped.
    fn stopped(&mut self, retired: &mut impl FnMut(T, M::Status)) -> M::Error {
        self.state.in_flight.abandon(retired);
        self.state.error.take_or(M::cancelled)
    }

    /// Finishes every started request and releases queued places.
    fn drain(&mut self, retired: &mut impl FnMut(T, M::Status)) {
        self.advance(retired, 0);
        self.release_queued();
        self.services
            .cache_session
            .finish_recovery(self.worktree.take());
    }

    /// Drains every admitted obligation and reports the outcome.
    fn conclude(&mut self, retired: &mut impl FnMut(T, M::Status)) -> Result<(), M::Error> {
        self.drain(retired);
        if self.stopping() {
            return Err(self.stopped(retired));
        }
        assert_eq!(
            self.state.in_flight.len(),
            0,
            "every admitted obligation reaches a terminal status"
        );
        Ok(())
    }

    /// Collects completions and starts ready work until at most `keep`
    /// obligations remain admitted, or after a failure or cancellation until
    /// every spawned request finished. Blocks on the runtime only while it
    /// must wait, so admission below the limit costs no runtime entry.
    fn advance(&mut self, retired: &mut impl FnMut(T, M::Status), keep: usize) {
        loop {
            // Coalesce ready completions, e.g. cache misses, before starting
            // the work they enable.
            while let Some(completion) = self.spawned.try_next() {
                self.process(completion);
            }
            self.schedule();
            self.state.in_flight.retire(&mut *retired);
            if self.spawned.is_idle() {
                // This pipeline is its operation's only transfer coordinator
                // and admission never refuses work while nothing is held, so
                // with nothing running every queued request was just started.
                assert!(
                    self.stopping()
                        || (self.state.queues.iter().all(|(_, queue)| queue.is_empty())
                            && !self.state.presence_groups.has_buffered()),
                    "an idle pipeline leaves no admissible request queued"
                );
                break;
            }
            if !self.stopping() && self.state.in_flight.len() <= keep {
                break;
            }
            let next = tokio::runtime::Handle::current().block_on(self.spawned.next());
            if let Some(completion) = next {
                self.process(completion);
            }
        }
    }

    /// Starts mode-specific work, then admits queued remote requests.
    fn schedule(&mut self) {
        let executor = self.services.remote_executor;
        if executor.is_cancelled() {
            return;
        }
        M::start(self);
        for id in self.state.pruned_waiters.drain(..) {
            executor.forget_transfer_waiter(id);
        }
        while let Some(work) = self.state.next_admissible_work(executor) {
            match work {
                AdmittedWork::Upload { upload, lease } => M::spawn_upload(self, upload, lease),
                AdmittedWork::Presence {
                    remote: remote_id,
                    index,
                    lease,
                } => {
                    let oid = self.state.in_flight.get(index).oid();
                    let limit = self.clients[&remote_id].presence_batch_limit();
                    if let Some(group) =
                        self.state
                            .presence_groups
                            .push(remote_id, limit, (index, oid, lease))
                    {
                        self.spawned
                            .spawn_presence(executor, &self.clients[&remote_id], group);
                    }
                }
            }
        }
        // Obligations arrive one at a time; a partial batch starts only once
        // its remote has no started probe, so batches fill while one runs.
        for (id, entries) in self.state.presence_groups.start_idle() {
            self.spawned
                .spawn_presence(executor, &self.clients[&id], entries);
        }
    }

    fn process(&mut self, completion: RemoteCompletion<M::Work>) {
        match completion {
            RemoteCompletion::Presence { index, result } => {
                let remote = self.state.in_flight.get(index).resolved_remote().id();
                self.state.presence_groups.finished(remote);
                match result {
                    Ok(true) => self.complete(index, M::PRESENT),
                    Ok(false) => M::absent(self, index),
                    Err(source) => {
                        let error = RemotePresenceError::presence_check(
                            self.services.remotes_catalog,
                            self.services.policy,
                            self.state.in_flight.get(index),
                            source,
                        );
                        self.state.record_error(index, error.into());
                    }
                }
            }
            RemoteCompletion::Work(work) => M::process(self, work),
        }
    }

    fn complete(&mut self, index: usize, status: M::Status) {
        self.state.in_flight.complete(index, status);
        self.progress.inc(self.state.in_flight.entries(index));
    }
}

impl<T: RemotePresenceObligation, M: Mode> Pipeline<'_, T, M> {
    /// Releases admission places of uploads that will never start.
    fn release_queued(&mut self) {
        self.state.abandon_queued_work();
        for id in self.state.pruned_waiters.drain(..) {
            self.services.remote_executor.forget_transfer_waiter(id);
        }
    }
}

impl<T: RemotePresenceObligation, M: Mode> Drop for Pipeline<'_, T, M> {
    /// Reached without draining only while a panic unwinds: spawned work is
    /// aborted (see [`Spawned`]), uncollected completions are lost, and queued
    /// admission places are released. A publisher collects nothing that
    /// needs persisting.
    fn drop(&mut self) {
        self.release_queued();
    }
}

impl<T: RemotePresenceObligation> PipelineState<T, Publish> {
    fn prepare_recovery(
        &self,
        mut ticket: CompletedCacheVerification,
        sources: &mut gat_io::RecoverySources<'_>,
    ) -> Result<
        ControlFlow<CompletedCacheVerification, gat_io::PreparedCacheVerification>,
        CacheVerificationFailure,
    > {
        // A failure can arrive while a verification or a previous page
        // is running. Recheck only unresolved objects before each refill.
        if let Some(frontier) = self.error.frontier() {
            ticket.retain_recovery(|oid| self.verification[oid].needed_before(frontier));
        }
        ticket.prepare_recovery(sources, |oid| {
            let first = self.verification.get(oid)?.minimum();
            Some(self.in_flight.get(first).representative_path().clone())
        })
    }
}

impl<T: RemotePresenceObligation> Pipeline<'_, T, Publish> {
    fn start_verification(&mut self, oids: Vec<Oid>, prepared: gat_io::PreparedCacheVerification) {
        let executor = self.services.remote_executor.clone();
        self.spawned.spawn(async move {
            let result = match executor.local(move || prepared.verify()).await {
                Ok(result) => result.map_err(Into::into),
                Err(source) => Err(CacheVerificationError::Worker(source)),
            };
            RemoteCompletion::Work(PublishWork::Verification { oids, result })
        });
    }

    /// Attributes a failed verification of `failed` to its lowest waiting
    /// obligation and retries the batch's other OIDs that are still needed
    /// before it.
    fn verification_failed(&mut self, failed: Oid, oids: Vec<Oid>, source: CacheVerificationError) {
        let error_index = self.state.verification_error_index(&[failed]);
        let path = self
            .state
            .in_flight
            .get(error_index)
            .representative_path()
            .clone();
        self.state.record_error(
            error_index,
            PublishError::Upload(cache_verification_error(path, source)),
        );
        self.state.retry_earlier_verification(oids);
    }

    fn apply_verified_batch(&mut self, oids: Vec<Oid>, verified: Vec<VerifiedCacheEntry>) {
        assert_eq!(
            verified.len(),
            oids.len(),
            "verification results remain aligned with the batch"
        );
        for (oid, verification) in oids.into_iter().zip(verified) {
            let waiting = self.state.resolve_verification(oid);
            let cancelled = self.services.remote_executor.is_cancelled();
            let status = match verification {
                VerifiedCacheEntry::Deferred => {
                    // A slower presence check may have added an earlier
                    // obligation while the rest of the batch was running.
                    for &index in waiting.iter() {
                        self.state.register_verification(oid, index);
                    }
                    continue;
                }
                // Completed cache-only checks still retire on cancellation. A
                // stopped worktree search has not established a cache miss.
                VerifiedCacheEntry::Missing if cancelled && self.worktree.is_some() => continue,
                VerifiedCacheEntry::Valid(_) if cancelled => continue,
                VerifiedCacheEntry::Valid(source) => {
                    for &index in waiting.iter() {
                        if let Err(source) =
                            enqueue_upload(&mut self.state, &self.clients, index, source.clone())
                        {
                            let error = worker_error(
                                self.services.remotes_catalog,
                                self.services.policy,
                                self.state.in_flight.get(index),
                                WorkerError::WriterOpen(source),
                            );
                            self.state.record_error(index, PublishError::Upload(error));
                        }
                    }
                    continue;
                }
                VerifiedCacheEntry::Missing => PublishStatus::CacheMissing,
                VerifiedCacheEntry::Corrupt => PublishStatus::CacheCorrupt,
            };
            for &index in waiting.iter() {
                self.complete(index, status);
            }
        }
    }
}

/// Queues `index`'s upload on its remote unless an earlier failure excludes
/// it. A remote that cannot prepare the write fails it without queueing.
fn enqueue_upload<T: RemotePresenceObligation>(
    state: &mut PipelineState<T, Publish>,
    clients: &BTreeMap<RemoteId, RemoteClient>,
    index: usize,
    source: VerifiedCacheObject,
) -> Result<(), RemoteError> {
    if state.error.excludes(index) {
        return Ok(());
    }
    let object = state.in_flight.get(index);
    let id = object.resolved_remote().id();
    let upload = PreparedUpload::new(object.oid(), &clients[&id], source, index)?;
    let position = state.positions[&id];
    let queue = &mut state.queues[position].1;
    if queue.is_empty() {
        state.scheduled.insert(position);
    }
    queue.uploads.push_back(QueuedUpload {
        index,
        buffer_bytes: upload.buffer_bytes(),
        upload,
    });
    Ok(())
}

fn cache_verification_error(path: GatPath, source: CacheVerificationError) -> UploadError {
    let (operation, source) = match source {
        CacheVerificationError::Verification(CacheVerificationFailure::Inspect {
            source, ..
        }) => (TransferCacheOperation::Verify, source),
        CacheVerificationError::Verification(CacheVerificationFailure::Recover {
            source, ..
        }) => (TransferCacheOperation::Recover, source),
        CacheVerificationError::Worker(source) => return UploadError::TaskFailed { path, source },
    };
    UploadError::Cache(TransferCacheError::new(operation, path, source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Obligations stream in one at a time. File presence still shares
    /// workers instead of starting one per obligation: a partial batch only
    /// starts while its remote has no started probe.
    #[test]
    fn streamed_file_presence_shares_workers_instead_of_one_per_obligation() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let remote = tempfile::tempdir().unwrap();
        let (_tmp, repo) = crate::transfer::fixtures::repository(&[(
            "origin",
            gat_io::remote_file_url_for_test(remote.path()),
        )]);
        let mut operation = crate::acquire_operation_without_desired_state(
            &repo,
            &gat_core::progress::NoopProgress,
        )
        .unwrap();
        let resolved = crate::transfer::fixtures::resolved(&operation, "origin");
        let mut pipeline = Pipeline::<PublishObject, Check>::new(
            operation.transfer_services(),
            ProgressHandle::default(),
        );
        let count = 200;
        let mut retired = 0;
        let mut record = |_: PublishObject, present: bool| {
            assert!(!present);
            retired += 1;
        };
        for tag in 0..count {
            pipeline
                .admit(publish_object(resolved.id(), tag), &mut record)
                .unwrap();
        }
        pipeline.conclude(&mut record).unwrap();
        assert_eq!(retired, usize::from(count));
        let submissions = pipeline.services.remote_executor.local_submissions();
        // Exact grouping depends on worker timing; one worker per obligation
        // would be `count`.
        assert!(
            submissions <= usize::from(count) / 4,
            "{submissions} workers for {count} obligations"
        );
    }

    fn assert_send_static<T: Send + 'static>() {}

    /// A pipeline state with every object admitted and queued for presence.
    fn admitted_state(objects: &[PublishObject]) -> PipelineState<PublishObject, Publish> {
        let mut state = PipelineState::default();
        for object in objects {
            let index = state.in_flight.admit(object.clone());
            state.queue_presence(index);
        }
        state
    }

    fn publish_object(remote_id: RemoteId, tag: u8) -> PublishObject {
        let mut bytes = [0; 32];
        bytes[0] = tag;
        PublishObject::new(
            Oid::from_bytes(bytes),
            GatPath::parse_canonical("f").unwrap(),
            ResolvedRemote::for_test(remote_id),
        )
    }

    #[test]
    fn publish_transport_types_are_worker_safe() {
        assert_send_static::<PublishObject>();
        assert_send_static::<PublishStatus>();
        assert_send_static::<PublishError>();
    }

    #[test]
    fn completed_obligations_retire_in_input_order() {
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a"]);
        let objects: Vec<_> = (0..4)
            .map(|tag| publish_object(handles[0].id(), tag))
            .collect();
        let mut state = admitted_state(&objects);
        for (index, status) in [
            (1, PublishStatus::AlreadyPresent),
            (3, PublishStatus::Uploaded),
            (0, PublishStatus::CacheMissing),
            (2, PublishStatus::CacheCorrupt),
        ] {
            state.in_flight.complete(index, status);
        }
        let mut retired = Vec::new();
        state.in_flight.retire(|object, status| {
            retired.push((object.oid.as_bytes()[0], status));
        });
        assert_eq!(
            retired,
            [
                (0, PublishStatus::CacheMissing),
                (1, PublishStatus::AlreadyPresent),
                (2, PublishStatus::CacheCorrupt),
                (3, PublishStatus::Uploaded),
            ]
        );
    }

    #[test]
    fn pipeline_state_groups_presence_in_remote_discovery_order() {
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a", "b"]);
        let a = handles[0].id();
        let b = handles[1].id();
        let objects = vec![
            publish_object(b, 0),
            publish_object(a, 1),
            publish_object(b, 2),
            publish_object(a, 3),
        ];

        let state = admitted_state(&objects);

        assert_eq!(
            state.queues.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![b, a]
        );
        assert_eq!(
            state.queues[0]
                .1
                .presence
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![0, 2]
        );
        assert_eq!(
            state.queues[1]
                .1
                .presence
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
    }

    #[test]
    fn verification_registration_shares_pending_work_until_resolved() {
        let mut state = PipelineState::<PublishObject, Publish>::default();
        let oid = Oid::from_bytes([7; 32]);
        state.register_verification(oid, 3);
        state.register_verification(oid, 1);
        assert_eq!(
            state
                .pending_verification
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [oid]
        );
        let waiting = &state.verification[&oid];
        assert_eq!(waiting.iter().copied().collect::<Vec<_>>(), [3, 1]);
        assert_eq!(waiting.minimum(), 1);
        state.pending_verification.clear();
        let waiting = state.resolve_verification(oid);
        assert_eq!(waiting.iter().copied().collect::<Vec<_>>(), [3, 1]);
        // A resolved OID leaves the map; a later obligation verifies again
        // against the cache session's memo.
        state.register_verification(oid, 5);
        assert_eq!(state.pending_verification.len(), 1);
    }

    #[test]
    fn an_earlier_obligation_joining_a_running_batch_takes_error_precedence() {
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a", "b"]);
        let mut first = publish_object(handles[0].id(), 1);
        let mut second = publish_object(handles[1].id(), 1);
        first.representative_path = GatPath::parse_canonical("earlier").unwrap();
        second.representative_path = GatPath::parse_canonical("later").unwrap();
        let oid = first.oid;
        let mut state = admitted_state(&[first, second]);

        state.register_verification(oid, 1);
        assert_eq!(state.start_verification_batch(), Some(vec![oid]));
        assert_eq!(state.verification_error_index(&[oid]), 1);
        state.register_verification(oid, 0);
        assert_eq!(state.verification_error_index(&[oid]), 0);
    }

    #[test]
    fn an_oid_pruned_past_the_frontier_is_verified_again_for_an_earlier_obligation() {
        let mut state = PipelineState::<PublishObject, Publish>::default();
        let error = || PublishError::Upload(UploadError::Cancelled);
        let oid = Oid::from_bytes([9; 32]);
        state.register_verification(oid, 10);
        state.record_error(8, error());
        assert_eq!(
            state.start_verification_batch(),
            None,
            "an OID wanted only past the frontier is not verified"
        );
        // A slower remote's presence check for an earlier obligation of the
        // same OID completes absent afterwards.
        state.register_verification(oid, 6);
        assert_eq!(state.start_verification_batch(), Some(vec![oid]));
        assert_eq!(state.verification_error_index(&[oid]), 6);
    }

    #[test]
    fn earlier_failure_prunes_pending_work_and_late_completions() {
        let mut state = PipelineState::<PublishObject, Publish>::default();
        let oid = |tag| Oid::from_bytes([tag; 32]);
        let error = || PublishError::Upload(UploadError::Cancelled);
        state.register_verification(oid(1), 1);
        state.register_verification(oid(4), 4);
        let running = state.start_verification_batch().unwrap();
        state.register_verification(oid(5), 5);
        let retry = state.start_verification_batch().unwrap();
        state.finish_verification_batch();
        state.retry_singly(retry);
        state.register_verification(oid(6), 6);
        state.record_error(3, error());
        assert!(state.pending_verification.is_empty());
        assert!(state.single_verification.is_empty());
        state.register_verification(oid(7), 7);
        state.finish_verification_batch();
        state.record_error(4, error());
        state.retry_earlier_verification(running);
        assert_eq!(state.verification.len(), 1);
        assert_eq!(state.start_verification_batch(), Some(vec![oid(1)]));
    }

    #[test]
    fn an_oid_dropped_from_a_failed_batch_is_verified_again_for_an_earlier_obligation() {
        let mut state = PipelineState::<PublishObject, Publish>::default();
        let error = || PublishError::Upload(UploadError::Cancelled);
        let [failing, later] = [Oid::from_bytes([1; 32]), Oid::from_bytes([2; 32])];
        state.register_verification(failing, 3);
        state.register_verification(later, 10);
        let batch = state.start_verification_batch().unwrap();
        state.finish_verification_batch();
        state.record_error(3, error());
        state.retry_earlier_verification(batch);
        assert_eq!(state.start_verification_batch(), None);
        state.register_verification(later, 2);
        assert_eq!(state.start_verification_batch(), Some(vec![later]));
        assert_eq!(state.verification_error_index(&[later]), 2);
    }

    #[test]
    fn verification_batches_are_bounded_without_waiting_for_a_full_batch() {
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a"]);
        let remote_id = handles[0].id();
        let objects = (0..(VERIFICATION_BATCH_SIZE + 3))
            .map(|tag| publish_object(remote_id, (tag).to_le_bytes()[0]))
            .collect::<Vec<_>>();
        let mut state = admitted_state(&objects);

        for object in &objects {
            state.pending_verification.push_back(object.oid);
        }

        assert_eq!(
            state.start_verification_batch().map(|batch| batch.len()),
            Some(VERIFICATION_BATCH_SIZE)
        );
        assert_eq!(
            state.start_verification_batch().map(|batch| batch.len()),
            Some(3)
        );
        assert_eq!(state.start_verification_batch(), None);
        assert_eq!(state.active_verifications, 2);
    }

    #[test]
    fn verification_overlaps_a_bounded_number_of_batches() {
        let mut state = PipelineState::<PublishObject, Publish>::default();
        let batches = MAX_ACTIVE_VERIFICATIONS + 1;
        state.pending_verification.extend(
            (0..batches * VERIFICATION_BATCH_SIZE)
                .map(|tag| Oid::from_bytes(*blake3::hash(&tag.to_le_bytes()).as_bytes())),
        );

        let started: Vec<_> = std::iter::from_fn(|| state.start_verification_batch()).collect();
        assert_eq!(started.len(), MAX_ACTIVE_VERIFICATIONS);
        let unique: BTreeSet<_> = started.iter().flatten().collect();
        assert_eq!(
            unique.len(),
            MAX_ACTIVE_VERIFICATIONS * VERIFICATION_BATCH_SIZE,
            "concurrent batches must be disjoint"
        );
        assert_eq!(
            state.pending_verification.len(),
            VERIFICATION_BATCH_SIZE,
            "a saturated pipeline leaves later misses queued"
        );

        state.finish_verification_batch();
        assert_eq!(
            state.start_verification_batch().map(|batch| batch.len()),
            Some(VERIFICATION_BATCH_SIZE)
        );
        assert_eq!(state.start_verification_batch(), None);
    }

    #[test]
    fn abandoned_uploads_release_their_transfer_admission_place() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remotes, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["a", "b"]);
        let [a, b] = [handles[0].id(), handles[1].id()];
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::tiny().remote);
        let clients: BTreeMap<_, _> = handles
            .into_iter()
            .map(|handle| (handle.id(), handle.client().clone()))
            .collect();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_root =
            gat_io::RepositoryLayout::at(cache_dir.path().to_owned()).resolve_cache_root(None);
        let (ingested, _) = cache_root
            .writer()
            .ingest(std::io::Cursor::new(b"payload"))
            .unwrap();
        let cache = cache_root.open_client();
        let Some(VerifiedCacheEntry::Valid(source)) = cache
            .commit_verified_objects(
                cache
                    .prepare_verification(&[ingested.oid])
                    .verify()
                    .unwrap(),
            )
            .unwrap()
            .pop()
        else {
            panic!("fixture source must be verified");
        };
        let mut objects = [publish_object(a, 0)];
        objects[0].oid = ingested.oid;
        let mut state = admitted_state(&objects);
        state.queues[0].1.presence.clear();
        enqueue_upload(&mut state, &clients, 0, source).unwrap();

        // Remote `a` is saturated, so its queued upload waits for admission
        // and owns the next opportunity once `a` has room again.
        let held = executor.try_transfer(a, 1).unwrap();
        assert!(state.next_admissible_work(&executor).is_none());
        drop(held);
        assert!(executor.try_transfer(b, 1).is_none());

        executor.cancellation().cancel();
        state.abandon_queued_work();
        for id in state.pruned_waiters.drain(..) {
            executor.forget_transfer_waiter(id);
        }
        assert!(state.queues[0].1.uploads.is_empty());
        assert!(executor.try_transfer(b, 1).is_some());
    }

    #[test]
    fn an_earlier_error_prunes_only_ineligible_queued_presence() {
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a", "b"]);
        let objects = (0..6)
            .map(|index| publish_object(handles[index % 2].id(), u8::try_from(index).unwrap()))
            .collect::<Vec<_>>();
        let mut state = admitted_state(&objects);
        state.record_error(4, PublishError::Upload(UploadError::Cancelled));
        let queued = |state: &PipelineState<PublishObject, Publish>| {
            let mut indices: Vec<_> = state
                .queues
                .iter()
                .flat_map(|(_, queue)| &queue.presence)
                .copied()
                .collect();
            indices.sort_unstable();
            indices
        };
        assert_eq!(queued(&state), [0, 1, 2, 3]);
        state.record_error(2, PublishError::Upload(UploadError::Cancelled));
        assert_eq!(queued(&state), [0, 1]);
        state.record_error(5, PublishError::Upload(UploadError::Cancelled));
        assert_eq!(queued(&state), [0, 1]);
    }

    #[test]
    fn late_verification_cannot_enqueue_uploads_beyond_the_error_frontier() {
        let directory = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(directory.path());
        let cache_root = repo.resolved_cache_root().unwrap();
        let cache = cache_root.open_client();
        let (_remotes, handles) = crate::remote_session::test_support::open_handles(&["a"]);
        let remote = handles[0].id();
        let clients = BTreeMap::from([(remote, handles[0].client().clone())]);
        let objects = (0..3)
            .map(|tag| {
                let (ingested, _) = cache_root
                    .writer()
                    .ingest(std::io::Cursor::new(vec![tag]))
                    .unwrap();
                cache.verify(&ingested.oid).unwrap();
                let mut object = publish_object(remote, tag);
                object.oid = ingested.oid;
                object
            })
            .collect::<Vec<_>>();
        let mut state = admitted_state(&objects);
        state.record_error(1, PublishError::Upload(UploadError::Cancelled));
        // Simulate verified completions arriving after the error was recorded.
        for index in [2, 0, 1] {
            let completed = cache
                .prepare_verification(&[objects[index].oid])
                .verify()
                .unwrap();
            let source = cache
                .commit_verified_objects(completed)
                .unwrap()
                .pop()
                .unwrap();
            let VerifiedCacheEntry::Valid(source) = source else {
                panic!("fixture source must be verified");
            };
            enqueue_upload(&mut state, &clients, index, source).unwrap();
        }
        let ready = &state.queues[state.positions[&remote]].1.uploads;
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].index, 0);
    }

    #[test]
    fn upload_reactivates_a_drained_remote_at_its_original_rotation_position() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remotes, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["a", "b", "c"]);
        let [a, b, c] = [handles[0].id(), handles[1].id(), handles[2].id()];
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::tiny().remote);
        let clients = handles
            .into_iter()
            .map(|handle| (handle.id(), handle.client().clone()))
            .collect();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_root =
            gat_io::RepositoryLayout::at(cache_dir.path().to_owned()).resolve_cache_root(None);
        let (ingested, _) = cache_root
            .writer()
            .ingest(std::io::Cursor::new(b"payload"))
            .unwrap();
        let cache = cache_root.open_client();
        let Some(VerifiedCacheEntry::Valid(source)) = cache
            .commit_verified_objects(
                cache
                    .prepare_verification(&[ingested.oid])
                    .verify()
                    .unwrap(),
            )
            .unwrap()
            .pop()
        else {
            panic!("fixture source must be verified");
        };
        let mut objects = [
            publish_object(a, 0),
            publish_object(b, 1),
            publish_object(c, 2),
            publish_object(a, 3),
        ];
        objects[1].oid = ingested.oid;
        let mut state = admitted_state(&objects);
        for index in [0, 1] {
            assert!(matches!(
                state.next_admissible_work(&executor),
                Some(AdmittedWork::Presence { index: admitted, .. }) if admitted == index
            ));
        }
        let b_position = state.positions[&b];
        assert!(!state.scheduled.contains(&b_position));
        enqueue_upload(&mut state, &clients, 1, source).unwrap();
        assert!(state.scheduled.contains(&b_position));

        for index in [2, 3] {
            assert!(matches!(
                state.next_admissible_work(&executor),
                Some(AdmittedWork::Presence { index: admitted, .. }) if admitted == index
            ));
        }
        assert!(matches!(
            state.next_admissible_work(&executor),
            Some(AdmittedWork::Upload { upload, .. }) if upload.index() == 1
        ));
        assert!(state.scheduled.is_empty());
    }

    #[test]
    fn deterministic_error_selection_uses_lowest_semantic_input_index() {
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a"]);
        let objects = vec![publish_object(handles[0].id(), 0)];
        let mut state = admitted_state(&objects);
        let error = |message: &'static str| {
            PublishError::Presence(RemotePresenceError::PresenceCheck {
                remote_name: Arc::from("a"),
                route: None,
                path: GatPath::parse_canonical("f").unwrap(),
                source: Box::new(std::io::Error::other(message)),
            })
        };

        state.record_error(3, error("completed first"));
        state.record_error(1, error("completed later"));
        state.record_error(2, error("must not replace the lower index"));

        assert_eq!(state.error.frontier(), Some(1));
    }

    #[test]
    fn failed_verification_resolves_earlier_shared_obligations_in_either_completion_order() {
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a"]);
        let objects = (0..4)
            .map(|tag| publish_object(handles[0].id(), tag))
            .collect::<Vec<_>>();
        let error = || PublishError::Upload(UploadError::Cancelled);
        for order in [[3, 2], [2, 3]] {
            let mut state = admitted_state(&objects);
            // Presence finished in reverse order; OID 0 is also needed by a
            // later publication, but must survive pruning for obligation 0.
            state.verification.insert(objects[0].oid, {
                let mut waiting = WaitingObligations::new(3);
                waiting.push(0);
                waiting
            });
            state
                .verification
                .insert(objects[1].oid, WaitingObligations::new(1));
            state
                .verification
                .insert(objects[2].oid, WaitingObligations::new(2));
            for index in order {
                state.record_error(index, error());
            }
            state.retry_earlier_verification(vec![objects[2].oid, objects[1].oid, objects[0].oid]);
            let retry = state.start_verification_batch().unwrap();
            assert_eq!(retry, [objects[1].oid, objects[0].oid]);
            assert_eq!(state.verification_error_index(&retry), 0);
            // The retried batch identifies obligation 1 as failing. OID 0
            // still needs verification, even though it completed presence last.
            state.finish_verification_batch();
            state.record_error(1, error());
            state.retry_earlier_verification(retry);
            assert_eq!(state.start_verification_batch(), Some(vec![objects[0].oid]));
            state.finish_verification_batch();
            state.record_error(0, error());
            assert_eq!(state.error.frontier(), Some(0));
            assert_eq!(state.start_verification_batch(), None);
        }
    }

    #[test]
    fn pipeline_scheduler_alternates_presence_and_upload() {
        let mut queue = RemoteQueues::<PreparedUpload>::default();
        let selected = (0..4)
            .map(|_| {
                let kind = queue.admission_order()[0];
                queue.last_admitted = Some(kind);
                kind
            })
            .collect::<Vec<_>>();

        assert_eq!(
            selected,
            vec![
                QueueKind::Presence,
                QueueKind::Upload,
                QueueKind::Presence,
                QueueKind::Upload,
            ]
        );
    }

    #[test]
    fn pipeline_scheduler_falls_back_to_the_other_work_class() {
        for last_admitted in [None, Some(QueueKind::Presence), Some(QueueKind::Upload)] {
            let queue = RemoteQueues {
                last_admitted,
                ..RemoteQueues::<PreparedUpload>::default()
            };
            let order = queue.admission_order();
            assert_ne!(order[0], order[1], "both work classes remain admissible");
        }
    }

    /// A test-driven pipeline: obligations are admitted directly and the
    /// test delivers their remote completions in any order it chooses.
    fn with_pipeline<M: Mode>(
        count: u8,
        test: impl FnOnce(&mut Pipeline<'_, PublishObject, M>, &mut Vec<(u8, M::Status)>),
    ) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let remote = tempfile::tempdir().unwrap();
        let (_tmp, repo) = crate::transfer::fixtures::repository(&[(
            "origin",
            gat_io::remote_file_url_for_test(remote.path()),
        )]);
        let mut operation = crate::acquire_operation_without_desired_state(
            &repo,
            &gat_core::progress::NoopProgress,
        )
        .unwrap();
        let resolved = crate::transfer::fixtures::resolved(&operation, "origin");
        let mut pipeline = Pipeline::<PublishObject, M>::new(
            operation.transfer_services(),
            ProgressHandle::default(),
        );
        for tag in 0..count {
            let object = publish_object(resolved.id(), tag);
            pipeline.state.in_flight.admit(object);
        }
        let mut retired = Vec::new();
        test(&mut pipeline, &mut retired);
    }

    /// Delivers a presence outcome as if its probe had been started.
    fn complete_presence<M: Mode>(
        pipeline: &mut Pipeline<'_, PublishObject, M>,
        index: usize,
        result: Result<bool, PresenceProbeError>,
    ) {
        let remote = pipeline.state.in_flight.get(index).resolved_remote().id();
        pipeline.state.presence_groups.mark_started_for_test(remote);
        pipeline.process(RemoteCompletion::Presence { index, result });
    }

    fn error_index<M: Mode>(pipeline: &Pipeline<'_, PublishObject, M>) -> Option<usize> {
        pipeline.state.error.frontier()
    }

    /// Every order in which four presence checks can complete, two of them
    /// failing, reports the lowest failing index, retires only what precedes
    /// it while running, and retires the later completion once it stops.
    #[test]
    fn presence_failures_report_the_lowest_index_in_every_completion_order() {
        let outcomes = [Some(true), None, Some(false), None];
        let mut orders = vec![vec![]];
        for _ in 0..outcomes.len() {
            orders = orders
                .into_iter()
                .flat_map(|order: Vec<usize>| {
                    (0..outcomes.len())
                        .filter(|index| !order.contains(index))
                        .map(|index| [order.clone(), vec![index]].concat())
                        .collect::<Vec<_>>()
                })
                .collect();
        }
        assert_eq!(orders.len(), 24);
        for order in orders {
            with_pipeline::<Check>(4, |pipeline, retired| {
                for &index in &order {
                    complete_presence(
                        pipeline,
                        index,
                        outcomes[index].ok_or(PresenceProbeError::Incomplete),
                    );
                    pipeline.state.in_flight.retire(|object, present| {
                        retired.push((object.oid.as_bytes()[0], present));
                    });
                }
                assert_eq!(error_index(pipeline), Some(1), "order {order:?}");
                assert_eq!(*retired, [(0, true)], "order {order:?}");
                let mut record = |object: PublishObject, present| {
                    retired.push((object.oid.as_bytes()[0], present));
                };
                assert!(matches!(
                    pipeline.conclude(&mut record),
                    Err(RemotePresenceError::PresenceCheck { .. })
                ));
                assert_eq!(*retired, [(0, true), (2, false)], "order {order:?}");
            });
        }
    }

    #[test]
    fn withdrawn_recovery_restarts_only_for_an_earlier_obligation_that_joined_late() {
        with_pipeline::<Publish>(3, |pipeline, _| {
            let first = pipeline.state.in_flight.get(0).clone();
            let oid = first.oid;
            let late = pipeline.state.in_flight.admit(first);
            pipeline.state.register_verification(oid, late);
            assert_eq!(pipeline.state.start_verification_batch(), Some(vec![oid]));
            let client = pipeline.services.cache_root.deferred_client();
            let ticket = client.prepare_verification(&[oid]).verify().unwrap();
            pipeline
                .state
                .record_error(2, PublishError::Upload(UploadError::Cancelled));
            let lock = gat_core::lock::Lock::default();
            let selection = gat_core::selection::Selection::root();
            let mut sources = gat_io::RecoverySources::from_lock(
                pipeline.services.recovery_source(),
                &lock,
                &selection,
                None,
            );
            let ticket = pipeline
                .state
                .prepare_recovery(ticket, &mut sources)
                .unwrap()
                .break_value()
                .expect("no new worker after the failure");
            let verified = client.commit_verified_objects(ticket).unwrap();
            pipeline.state.register_verification(oid, 0);
            pipeline.state.finish_verification_batch();
            pipeline.apply_verified_batch(vec![oid], verified);
            assert_eq!(pipeline.state.start_verification_batch(), Some(vec![oid]));
            assert_eq!(
                pipeline
                    .state
                    .resolve_verification(oid)
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                [0]
            );
        });
    }

    /// An upload failure does not hide an earlier obligation that is still
    /// waiting for cache verification.
    #[test]
    fn an_upload_failure_waits_for_earlier_unverified_obligations() {
        with_pipeline::<Publish>(3, |pipeline, retired| {
            // Obligation 0 is absent and waits for verification of an object
            // the cache does not hold; obligation 2's upload fails first.
            complete_presence(pipeline, 0, Ok(false));
            pipeline.process(RemoteCompletion::Work(PublishWork::Upload(
                ExecutedUpload {
                    result_index: 2,
                    result: Err(crate::transfer::upload::WorkerError::Cancelled),
                },
            )));
            complete_presence(pipeline, 1, Ok(true));
            assert_eq!(error_index(pipeline), Some(2));
            let mut record = |object: PublishObject, status| {
                retired.push((object.oid.as_bytes()[0], status));
            };
            assert!(matches!(
                pipeline.conclude(&mut record),
                Err(PublishError::Upload(UploadError::Cancelled))
            ));
            assert_eq!(
                *retired,
                [
                    (0, PublishStatus::CacheMissing),
                    (1, PublishStatus::AlreadyPresent)
                ]
            );
        });
    }

    /// A presence failure for an earlier obligation replaces a later
    /// upload failure even when it arrives last.
    #[test]
    fn an_earlier_presence_failure_replaces_a_later_upload_failure() {
        with_pipeline::<Publish>(3, |pipeline, _| {
            pipeline.process(RemoteCompletion::Work(PublishWork::Upload(
                ExecutedUpload {
                    result_index: 2,
                    result: Err(crate::transfer::upload::WorkerError::Cancelled),
                },
            )));
            complete_presence(pipeline, 1, Err(PresenceProbeError::Incomplete));
            assert_eq!(error_index(pipeline), Some(1));
            complete_presence(pipeline, 0, Ok(true));
            assert!(matches!(
                pipeline.conclude(&mut |_, _| {}),
                Err(PublishError::Presence(
                    RemotePresenceError::PresenceCheck { .. }
                ))
            ));
        });
    }

    /// Cancellation with presence checks still queued starts none of them
    /// and reports cancellation, in either mode.
    #[test]
    fn cancellation_while_queued_starts_nothing_and_reports_cancellation() {
        fn cancel_queued<M: Mode>(pipeline: &mut Pipeline<'_, PublishObject, M>) -> M::Error {
            for index in 0..2 {
                pipeline.open_remote(index).unwrap();
                pipeline.state.queue_presence(index);
            }
            pipeline.services.remote_executor.cancellation().cancel();
            let error = pipeline
                .conclude(&mut |_, _| panic!("nothing completes"))
                .unwrap_err();
            assert!(pipeline.spawned.is_idle());
            error
        }
        with_pipeline::<Check>(2, |pipeline, _| {
            assert!(matches!(
                cancel_queued(pipeline),
                RemotePresenceError::Cancelled
            ));
        });
        with_pipeline::<Publish>(2, |pipeline, _| {
            assert!(matches!(
                cancel_queued(pipeline),
                PublishError::Upload(UploadError::Cancelled)
            ));
        });
    }

    /// Cancellation while presence checks run drains them, retires what
    /// completed, and reports cancellation; unstarted checks report
    /// cancellation instead of running.
    #[test]
    fn cancellation_while_active_drains_started_checks() {
        with_pipeline::<Check>(2, |pipeline, retired| {
            for index in 0..2 {
                pipeline.open_remote(index).unwrap();
                pipeline.state.queue_presence(index);
            }
            pipeline.schedule();
            // The first check has run; the second may not have started.
            let first = tokio::runtime::Handle::current()
                .block_on(pipeline.spawned.next())
                .unwrap();
            pipeline.services.remote_executor.cancellation().cancel();
            pipeline.process(first);
            let mut record = |object: PublishObject, present| {
                retired.push((object.oid.as_bytes()[0], present));
            };
            assert!(matches!(
                pipeline.conclude(&mut record),
                Err(RemotePresenceError::Cancelled)
            ));
            assert!(pipeline.spawned.is_idle(), "every started check drained");
            assert_eq!(retired.first(), Some(&(0, false)));
        });
    }

    /// Cancellation during cache verification lets the running batch finish
    /// but starts no upload, and reports cancellation.
    #[test]
    fn cancellation_during_verification_starts_no_upload() {
        with_pipeline::<Publish>(1, |pipeline, retired| {
            pipeline.open_remote(0).unwrap();
            complete_presence(pipeline, 0, Ok(false));
            Publish::start(pipeline);
            assert!(!pipeline.spawned.is_idle());
            pipeline.services.remote_executor.cancellation().cancel();
            let mut record = |object: PublishObject, status| {
                retired.push((object.oid.as_bytes()[0], status));
            };
            assert!(matches!(
                pipeline.conclude(&mut record),
                Err(PublishError::Upload(UploadError::Cancelled))
            ));
            assert!(pipeline.spawned.is_idle());
            assert!(
                pipeline
                    .state
                    .queues
                    .iter()
                    .all(|(_, queue)| queue.is_empty())
            );
            assert_eq!(*retired, [(0, PublishStatus::CacheMissing)]);
        });
    }

    /// A verification worker failure, which names no object.
    fn worker_failure() -> CacheVerificationError {
        let aborted = tokio::runtime::Handle::current().block_on(async {
            let task = tokio::spawn(std::future::pending::<()>());
            task.abort();
            task.await.unwrap_err()
        });
        CacheVerificationError::Worker(aborted)
    }

    /// Delivers the verification of `oids` as failed by [`worker_failure`].
    fn fail_verification(pipeline: &mut Pipeline<'_, PublishObject, Publish>, oids: Vec<Oid>) {
        pipeline.process(RemoteCompletion::Work(PublishWork::Verification {
            oids,
            result: Err(worker_failure()),
        }));
    }

    /// A worker failure that names no object, however admission grouped
    /// the batch and whatever order the retries complete in, lands on the
    /// lowest obligation whose object fails on its own.
    #[test]
    fn unnamed_verification_failures_are_retried_singly_in_any_grouping() {
        for (grouping, retry_order) in [
            (vec![vec![3, 1]], [3, 1]),
            (vec![vec![3, 1]], [1, 3]),
            (vec![vec![3], vec![1]], [1, 3]),
            (vec![vec![1, 3]], [3, 1]),
        ] {
            with_pipeline::<Publish>(4, |pipeline, _| {
                let all: Vec<Oid> = (0..4)
                    .map(|index| pipeline.state.in_flight.get(index).oid)
                    .collect();
                let oid = |index: usize| all[index];
                // Presence completion order decides batch membership.
                let mut batches = Vec::new();
                for group in &grouping {
                    for index in group {
                        pipeline.state.register_verification(oid(*index), *index);
                    }
                    let started = pipeline.state.start_verification_batch().unwrap();
                    assert_eq!(started.len(), group.len());
                    batches.push(started);
                }
                for batch in batches {
                    fail_verification(pipeline, batch);
                }
                if grouping.len() == 1 {
                    assert_eq!(error_index(pipeline), None, "the batch is retried first");
                    let mut singles = Vec::new();
                    while let Some(single) = pipeline.state.start_verification_batch() {
                        assert_eq!(single.len(), 1);
                        singles.extend(single);
                    }
                    assert_eq!(
                        singles,
                        [oid(1), oid(3)],
                        "singles start lowest waiting obligation first"
                    );
                    for index in retry_order {
                        if !pipeline.state.verification.contains_key(&oid(index)) {
                            continue;
                        }
                        fail_verification(pipeline, vec![oid(index)]);
                    }
                }
                assert_eq!(
                    error_index(pipeline),
                    Some(1),
                    "{grouping:?} {retry_order:?}"
                );
            });
        }
    }

    /// Cancellation observed while a batch that failed without naming its
    /// object is verified again one object at a time starts no further
    /// single verification: the singles already running drain, the rest
    /// never run, and the outcome is cancellation.
    #[test]
    fn cancellation_stops_the_single_object_reverification_pass() {
        let count = MAX_ACTIVE_VERIFICATIONS + 2;
        with_pipeline::<Publish>(u8::try_from(count).unwrap(), |pipeline, retired| {
            for index in 0..count {
                let oid = pipeline.state.in_flight.get(index).oid;
                pipeline.state.register_verification(oid, index);
            }
            let batch = pipeline.state.start_verification_batch().unwrap();
            assert_eq!(batch.len(), count);
            fail_verification(pipeline, batch);
            assert_eq!(pipeline.state.single_verification.len(), count);
            // The first singles run against the real cache, which holds none
            // of these objects.
            Publish::start(pipeline);
            let unstarted = count - MAX_ACTIVE_VERIFICATIONS;
            assert_eq!(pipeline.state.single_verification.len(), unstarted);
            pipeline.services.remote_executor.cancellation().cancel();
            let mut record = |object: PublishObject, status| {
                retired.push((object.oid.as_bytes()[0], status));
            };
            assert!(matches!(
                pipeline.conclude(&mut record),
                Err(PublishError::Upload(UploadError::Cancelled))
            ));
            assert!(pipeline.spawned.is_idle());
            assert_eq!(
                pipeline.state.single_verification.len(),
                unstarted,
                "no single verification starts after cancellation"
            );
            let expected: Vec<_> = (0..MAX_ACTIVE_VERIFICATIONS)
                .map(|tag| (u8::try_from(tag).unwrap(), PublishStatus::CacheMissing))
                .collect();
            assert_eq!(*retired, expected);
        });
    }
}
