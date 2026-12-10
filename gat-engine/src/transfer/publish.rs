use super::presence::{
    PresenceGroups, PresenceProbeError, RemotePresenceError, RemotePresenceObligation,
    open_obligation_handles,
};
use super::upload::{
    ExecutedUpload, PreparedUpload, UploadError, cache_error_kind, execute_upload, worker_error,
};
use crate::ProgressUpdates;
use crate::cache_session::CacheVerificationError;
use crate::operation::Operation;
use crate::path_policy::ResolvedRemote;
use crate::remote_catalog::RemoteId;
use crate::remote_executor::RemoteExecutor;
use crate::remote_session::RemoteHandle;
use futures::stream::{BoxStream, SelectAll};
use futures::{FutureExt, StreamExt};
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_io::{CacheError, CompletedCacheVerification, VerifiedCacheEntry, VerifiedCacheObject};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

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

/// The terminal result for one publication obligation, aligned with the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishStatus {
    AlreadyPresent,
    Uploaded,
    CacheMissing,
    CacheCorrupt,
}

/// Publication results in the same order as the input objects.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublishOutcome {
    pub statuses: Vec<PublishStatus>,
}

/// Everything one bounded publication window can fail with.
#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error(transparent)]
    Presence(#[from] RemotePresenceError),
    #[error(transparent)]
    Upload(#[from] UploadError),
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
}

#[derive(Clone, Copy)]
enum CacheRejection {
    Missing,
    Corrupt,
}

impl CacheRejection {
    const fn status(self) -> PublishStatus {
        match self {
            Self::Missing => PublishStatus::CacheMissing,
            Self::Corrupt => PublishStatus::CacheCorrupt,
        }
    }
}

enum VerificationState {
    Running { waiting: WaitingObligations },
    Valid { source: VerifiedCacheObject },
    Invalid { rejection: CacheRejection },
}

/// The next action after a remote reports an object missing.
enum VerificationAction {
    Wait,
    Upload(VerifiedCacheObject),
    Reject(CacheRejection),
}

/// An admitted job owns both its queued payload and its lifetime-bound permit.
#[allow(
    clippy::large_enum_variant,
    reason = "One transient admitted job is consumed immediately; boxing would allocate per upload"
)]
enum AdmittedWork {
    Presence {
        remote: RemoteId,
        index: usize,
        lease: crate::remote_executor::PresenceLease,
    },
    Upload {
        upload: PreparedUpload,
        lease: crate::remote_executor::TransferLease,
    },
}

enum RemoteCompletion {
    Presence {
        index: usize,
        result: Result<bool, PresenceProbeError>,
    },
    Upload {
        upload: ExecutedUpload,
    },
    Verification {
        oids: Vec<Oid>,
        result: Result<CompletedCacheVerification, CacheVerificationError>,
    },
}

#[derive(Default)]
struct RemoteQueues {
    presence: VecDeque<usize>,
    uploads: VecDeque<PreparedUpload>,
    last_admitted: Option<QueueKind>,
}

impl RemoteQueues {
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

struct PipelineState {
    queues: Vec<(RemoteId, RemoteQueues)>,
    positions: BTreeMap<RemoteId, usize>,
    scheduled: BTreeSet<usize>,
    pruned_waiters: Vec<RemoteId>,
    next_remote: usize,
    verification: BTreeMap<Oid, VerificationState>,
    pending_verification: VecDeque<Oid>,
    active_verifications: usize,
    statuses: Vec<Option<PublishStatus>>,
    error: Option<(usize, PublishError)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueKind {
    Presence,
    Upload,
}

struct RemoteScheduler<'a, T> {
    executor: &'a RemoteExecutor,
    handles: &'a BTreeMap<RemoteId, RemoteHandle>,
    objects: &'a [T],
}

impl PipelineState {
    fn new(objects: &[impl RemotePresenceObligation]) -> Self {
        let mut queues = Vec::<(RemoteId, RemoteQueues)>::new();
        let mut positions = BTreeMap::new();
        for (index, object) in objects.iter().enumerate() {
            let id = object.resolved_remote().id();
            let position = *positions.entry(id).or_insert_with(|| {
                let position = queues.len();
                queues.push((id, RemoteQueues::default()));
                position
            });
            queues[position].1.presence.push_back(index);
        }
        Self {
            scheduled: (0..queues.len()).collect(),
            queues,
            positions,
            pruned_waiters: Vec::new(),
            next_remote: 0,
            verification: BTreeMap::new(),
            pending_verification: VecDeque::new(),
            active_verifications: 0,
            statuses: vec![None; objects.len()],
            error: None,
        }
    }

    fn register_verification(&mut self, oid: Oid, index: usize) -> VerificationAction {
        match self.verification.entry(oid) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(VerificationState::Running {
                    waiting: WaitingObligations::new(index),
                });
                self.pending_verification.push_back(oid);
                VerificationAction::Wait
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => match entry.get_mut() {
                VerificationState::Running { waiting } => {
                    waiting.push(index);
                    VerificationAction::Wait
                }
                VerificationState::Valid { source } => VerificationAction::Upload(source.clone()),
                VerificationState::Invalid { rejection } => VerificationAction::Reject(*rejection),
            },
        }
    }

    fn resolve_verification(
        &mut self,
        oid: Oid,
        resolved: VerificationState,
    ) -> WaitingObligations {
        let entry = self
            .verification
            .get_mut(&oid)
            .expect("completed verification has an entry");
        let VerificationState::Running { waiting } = std::mem::replace(entry, resolved) else {
            unreachable!("completed verification has waiting obligations")
        };
        waiting
    }

    fn record_error(&mut self, index: usize, error: PublishError) {
        if self
            .error
            .as_ref()
            .is_none_or(|(current_index, _)| index < *current_index)
        {
            self.error = Some((index, error));
            // Only a newly earlier failure changes eligibility. Do not rescan
            // the entire window on every successful admission.
            self.scheduled.retain(|position| {
                let (id, queue) = &mut self.queues[*position];
                queue.presence.retain(|pending| *pending < index);
                let had_uploads = !queue.uploads.is_empty();
                queue.uploads.retain(|pending| pending.index() < index);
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
        if let Some((frontier, _)) = &self.error {
            let frontier = *frontier;
            self.pending_verification.retain(|oid| {
                matches!(self.verification.get(oid), Some(VerificationState::Running { waiting })
                    if waiting.iter().any(|index| *index < frontier))
            });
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

    /// Drops uploads that will never be admitted, so their remotes do not keep
    /// a transfer-admission place after the window ends.
    fn abandon_queued_uploads(&mut self) {
        for (id, queue) in &mut self.queues {
            if !queue.uploads.is_empty() {
                queue.uploads.clear();
                self.pruned_waiters.push(*id);
            }
        }
    }

    fn verification_error_index(&self, oids: &[Oid]) -> usize {
        oids.iter()
            .filter_map(|oid| match self.verification.get(oid) {
                Some(VerificationState::Running { waiting }) => Some(waiting.minimum()),
                _ => None,
            })
            .min()
            .expect("a verification batch has at least one waiting obligation")
    }

    fn retry_earlier_verification(&mut self, oids: Vec<Oid>, error_index: usize) {
        // A failed batch has no committed results. Its earlier obligations
        // must resolve before the final semantic error can be selected.
        self.pending_verification
            .extend(oids.into_iter().filter(|oid| {
                matches!(self.verification.get(oid), Some(VerificationState::Running { waiting })
                if waiting.iter().any(|index| *index < error_index))
            }));
    }

    fn next_admissible_work(&mut self, executor: &RemoteExecutor) -> Option<AdmittedWork> {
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
                        .map(PreparedUpload::buffer_bytes)
                        .and_then(|bytes| {
                            let lease = executor.try_transfer(*id, bytes)?;
                            Some(AdmittedWork::Upload {
                                upload: queue.uploads.pop_front().unwrap(),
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

/// Publishes one already-bounded window through a single async pipeline.
///
/// Presence and upload jobs share one bounded completion stream. Cache
/// verification is deduplicated by OID, and results remain aligned with the
/// original publication obligations.
#[allow(
    clippy::missing_panics_doc,
    reason = "Verification preserves one result per input OID"
)]
pub fn publish_window(
    operation: &mut Operation<'_>,
    objects: &[impl RemotePresenceObligation + Sync],
    progress: &mut ProgressUpdates,
) -> Result<PublishOutcome, PublishError> {
    if objects.is_empty() {
        return Ok(PublishOutcome::default());
    }

    for object in objects {
        operation
            .remotes_catalog()
            .validate_id(object.resolved_remote().id())
            .and_then(|()| operation.policy().validate_remote(object.resolved_remote()))
            .map_err(RemotePresenceError::Identity)?;
    }
    let mut state = PipelineState::new(objects);

    let mut services = operation.window_services();
    let handles = open_obligation_handles(&mut services, objects, progress.task())?;

    progress.set_activity(gat_core::progress::ProgressActivity::Working);
    tokio::runtime::Handle::current().block_on(async move {
        let scheduler = RemoteScheduler {
            executor: services.remote_executor,
            handles: &handles,
            objects,
        };
        let mut completions = SelectAll::<BoxStream<'_, RemoteCompletion>>::new();
        refill_remote_work(&mut state, &mut completions, &scheduler);

        while let Some(completion) = progress.wait(completions.next()).await {
            // Coalesce ready cache misses before starting verification, but
            // process completions directly without building a second buffer.
            let ready = std::iter::once(completion).chain(std::iter::from_fn(|| {
                completions.next().now_or_never().flatten()
            }));
            for completion in ready {
                match completion {
                    RemoteCompletion::Presence { index, result } => match result {
                        Ok(true) => {
                            complete_obligation(
                                &mut state.statuses,
                                index,
                                PublishStatus::AlreadyPresent,
                                progress,
                            );
                        }
                        Ok(false) => {
                            let oid = objects[index].oid();
                            match state.register_verification(oid, index) {
                                VerificationAction::Wait => {}
                                VerificationAction::Upload(source) => {
                                    enqueue_upload(&mut state, &handles, objects, index, source);
                                }
                                VerificationAction::Reject(rejection) => {
                                    complete_obligation(
                                        &mut state.statuses,
                                        index,
                                        rejection.status(),
                                        progress,
                                    );
                                }
                            }
                        }
                        Err(source) => state.record_error(
                            index,
                            PublishError::Presence(RemotePresenceError::presence_check(
                                services.remotes_catalog,
                                services.policy,
                                &objects[index],
                                source,
                            )),
                        ),
                    },
                    RemoteCompletion::Upload { upload } => {
                        let ExecutedUpload {
                            result_index: index,
                            result,
                        } = upload;
                        match result {
                            Ok(()) => {
                                complete_obligation(
                                    &mut state.statuses,
                                    index,
                                    PublishStatus::Uploaded,
                                    progress,
                                );
                            }
                            Err(source) => state.record_error(
                                index,
                                PublishError::Upload(worker_error(
                                    services.remotes_catalog,
                                    services.policy,
                                    &objects[index],
                                    source,
                                )),
                            ),
                        }
                    }
                    RemoteCompletion::Verification { oids, result } => {
                        state.finish_verification_batch();
                        let result = result.and_then(|completed| {
                            services
                                .cache_session
                                .commit_verification(services.cache_root, completed)
                        });
                        match result {
                            Ok(verified) => apply_verified_batch(
                                &mut state, &handles, objects, oids, verified, progress,
                            ),
                            Err(source) => {
                                let error_index = source.oid().map_or_else(
                                    || state.verification_error_index(&oids),
                                    |oid| state.verification_error_index(&[oid]),
                                );
                                state.record_error(
                                    error_index,
                                    PublishError::Upload(cache_verification_error(
                                        objects[error_index].representative_path().clone(),
                                        source,
                                    )),
                                );
                                state.retry_earlier_verification(oids, error_index);
                            }
                        }
                    }
                }
            }

            // Nothing in this pipeline invalidates the cache memo, so concurrent
            // batches commit against the generation they were prepared from.
            while !services.remote_executor.is_cancelled()
                && let Some(oids) = state.start_verification_batch()
            {
                let prepared = services
                    .cache_session
                    .prepare_verification(services.cache_root, &oids);
                completions.push(
                    async move {
                        let result = match services
                            .remote_executor
                            .local(move || prepared.verify())
                            .await
                        {
                            Ok(result) => result.map_err(Into::into),
                            Err(source) => Err(CacheVerificationError::Worker(source)),
                        };
                        RemoteCompletion::Verification { oids, result }
                    }
                    .into_stream()
                    .boxed(),
                );
            }
            refill_remote_work(&mut state, &mut completions, &scheduler);
        }

        // Cancellation stops admission with uploads still queued.
        state.abandon_queued_uploads();
        for id in state.pruned_waiters.drain(..) {
            services.remote_executor.forget_transfer_waiter(id);
        }
        progress.flush();
        if let Some((_, error)) = state.error {
            return Err(error);
        }
        if services.remote_executor.is_cancelled() {
            return Err(PublishError::Upload(UploadError::Cancelled));
        }

        Ok(PublishOutcome {
            statuses: terminal_statuses(state.statuses),
        })
    })
}

fn refill_remote_work<'a>(
    state: &mut PipelineState,
    completions: &mut SelectAll<BoxStream<'a, RemoteCompletion>>,
    scheduler: &'a RemoteScheduler<'a, impl RemotePresenceObligation + Sync>,
) {
    for id in state.pruned_waiters.drain(..) {
        scheduler.executor.forget_transfer_waiter(id);
    }
    let presence_completions = |id, entries| {
        super::presence::presence_stream(
            scheduler.executor,
            scheduler.handles[&id].client().clone(),
            entries,
        )
        .map(|(index, result)| RemoteCompletion::Presence { index, result })
        .boxed()
    };
    let mut presence = PresenceGroups::default();
    while let Some(work) = state.next_admissible_work(scheduler.executor) {
        match work {
            AdmittedWork::Upload { upload, lease } => {
                completions.push(
                    async move {
                        let _lease = lease;
                        let upload = execute_upload(scheduler.executor, upload).await;
                        RemoteCompletion::Upload { upload }
                    }
                    .into_stream()
                    .boxed(),
                );
            }
            AdmittedWork::Presence {
                remote: remote_id,
                index,
                lease,
            } => {
                let oid = scheduler.objects[index].oid();
                let limit = scheduler.handles[&remote_id]
                    .client()
                    .presence_batch_limit();
                let entry = (index, oid, lease);
                if let Some(group) = presence.push(remote_id, limit, entry) {
                    completions.push(presence_completions(remote_id, group));
                }
            }
        }
    }
    // Partial batches start immediately; admission keeps its existing fair
    // remote/work-class order rather than filling one remote ahead of others.
    for (id, group) in presence.remaining() {
        completions.push(presence_completions(id, group));
    }
}

fn apply_verified_batch(
    state: &mut PipelineState,
    handles: &BTreeMap<RemoteId, RemoteHandle>,
    objects: &[impl RemotePresenceObligation],
    oids: Vec<Oid>,
    verified: Vec<VerifiedCacheEntry>,
    progress: &mut ProgressUpdates,
) {
    assert_eq!(
        verified.len(),
        oids.len(),
        "verification results remain aligned with the batch"
    );
    for (oid, verification) in oids.into_iter().zip(verified) {
        let rejection = match verification {
            VerifiedCacheEntry::Valid(source) => {
                let WaitingObligations { first, additional } = state.resolve_verification(
                    oid,
                    VerificationState::Valid {
                        source: source.clone(),
                    },
                );
                enqueue_upload(state, handles, objects, first, source.clone());
                for index in additional {
                    enqueue_upload(state, handles, objects, index, source.clone());
                }
                continue;
            }
            VerifiedCacheEntry::Missing => CacheRejection::Missing,
            VerifiedCacheEntry::Corrupt => CacheRejection::Corrupt,
        };
        let waiting = state.resolve_verification(oid, VerificationState::Invalid { rejection });
        for &index in waiting.iter() {
            complete_obligation(&mut state.statuses, index, rejection.status(), progress);
        }
    }
}

fn enqueue_upload(
    state: &mut PipelineState,
    handles: &BTreeMap<RemoteId, RemoteHandle>,
    objects: &[impl RemotePresenceObligation],
    index: usize,
    source: VerifiedCacheObject,
) {
    if state
        .error
        .as_ref()
        .is_some_and(|(frontier, _)| index >= *frontier)
    {
        return;
    }
    let object = &objects[index];
    let id = object.resolved_remote().id();
    let position = state.positions[&id];
    let queue = &mut state.queues[position].1;
    if queue.is_empty() {
        state.scheduled.insert(position);
    }
    queue.uploads.push_back(PreparedUpload::new(
        object.oid(),
        handles[&id].client(),
        source,
        index,
    ));
}

fn cache_verification_error(path: GatPath, source: CacheVerificationError) -> UploadError {
    match source {
        CacheVerificationError::Verification(source) => cache_error(path, source.into_source()),
        CacheVerificationError::Worker(source) => UploadError::TaskFailed { path, source },
    }
}

fn cache_error(path: GatPath, source: CacheError) -> UploadError {
    UploadError::CacheVerification {
        kind: cache_error_kind(&source),
        path,
        source: super::TransferCacheSource::new(source),
    }
}

fn terminal_statuses(statuses: Vec<Option<PublishStatus>>) -> Vec<PublishStatus> {
    statuses
        .into_iter()
        .map(|status| status.expect("every publish object reaches a terminal status"))
        .collect()
}

fn complete_obligation(
    statuses: &mut [Option<PublishStatus>],
    index: usize,
    status: PublishStatus,
    progress: &mut ProgressUpdates,
) {
    assert!(
        statuses[index].replace(status).is_none(),
        "publication obligation completed more than once"
    );
    progress.inc(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::progress::{ActivityBackend, ProgressActivity, ProgressTask};
    use std::sync::{Arc, Mutex};

    #[test]
    fn push_refill_groups_admitted_file_presence_into_one_worker() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let objects: Vec<_> = (0..128)
            .map(|tag| publish_object(handles[0].id(), tag))
            .collect();
        let handles = BTreeMap::from([(handles[0].id(), handles[0].clone())]);
        let scheduler = RemoteScheduler {
            executor: &executor,
            handles: &handles,
            objects: &objects,
        };
        let mut state = PipelineState::new(&objects);
        let mut completions = SelectAll::new();
        refill_remote_work(&mut state, &mut completions, &scheduler);

        let results = runtime.block_on(completions.collect::<Vec<_>>());
        assert_eq!(results.len(), 128);
        for (expected, result) in results.into_iter().enumerate() {
            assert!(
                matches!(result, RemoteCompletion::Presence { index, result: Ok(false) } if index == expected)
            );
        }
        assert_eq!(executor.local_submissions(), 1);
    }

    #[derive(Default)]
    struct RecordingBackend {
        increments: Mutex<Vec<u64>>,
    }

    impl ActivityBackend for RecordingBackend {
        fn inc(&self, delta: u64) {
            self.increments.lock().unwrap().push(delta);
        }

        fn set_activity(&self, _activity: &ProgressActivity) {}

        fn finish(&self) {}
    }

    fn assert_send_static<T: Send + 'static>() {}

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
        assert_send_static::<PublishOutcome>();
        assert_send_static::<PublishError>();
    }

    #[test]
    fn terminal_statuses_preserve_input_order() {
        let statuses = vec![
            Some(PublishStatus::CacheMissing),
            Some(PublishStatus::AlreadyPresent),
            Some(PublishStatus::Uploaded),
            Some(PublishStatus::CacheCorrupt),
        ];

        assert_eq!(
            terminal_statuses(statuses),
            vec![
                PublishStatus::CacheMissing,
                PublishStatus::AlreadyPresent,
                PublishStatus::Uploaded,
                PublishStatus::CacheCorrupt,
            ]
        );
    }

    #[test]
    fn completing_obligations_increments_each_terminal_result_once() {
        let backend = Arc::new(RecordingBackend::default());
        let task = ProgressTask::from_backend(backend.clone());
        let mut progress = ProgressUpdates::new(task.handle());
        let mut statuses = vec![None; 4];

        complete_obligation(
            &mut statuses,
            1,
            PublishStatus::AlreadyPresent,
            &mut progress,
        );
        complete_obligation(&mut statuses, 3, PublishStatus::Uploaded, &mut progress);
        complete_obligation(&mut statuses, 0, PublishStatus::CacheMissing, &mut progress);
        complete_obligation(&mut statuses, 2, PublishStatus::CacheCorrupt, &mut progress);

        assert_eq!(
            terminal_statuses(statuses),
            vec![
                PublishStatus::CacheMissing,
                PublishStatus::AlreadyPresent,
                PublishStatus::CacheCorrupt,
                PublishStatus::Uploaded,
            ]
        );

        progress.flush();
        assert_eq!(*backend.increments.lock().unwrap(), vec![4]);
    }

    #[test]
    #[should_panic(expected = "publication obligation completed more than once")]
    fn completing_an_obligation_twice_is_rejected() {
        let backend = Arc::new(RecordingBackend::default());
        let task = ProgressTask::from_backend(backend);
        let mut progress = ProgressUpdates::new(task.handle());
        let mut statuses = vec![None];

        complete_obligation(
            &mut statuses,
            0,
            PublishStatus::AlreadyPresent,
            &mut progress,
        );
        complete_obligation(&mut statuses, 0, PublishStatus::Uploaded, &mut progress);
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

        let state = PipelineState::new(&objects);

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
    fn verification_registration_shares_pending_work_and_reuses_rejection() {
        let mut state = PipelineState::new(&[] as &[PublishObject]);
        let oid = Oid::from_bytes([7; 32]);
        assert!(matches!(
            state.register_verification(oid, 3),
            VerificationAction::Wait
        ));
        assert!(matches!(
            state.register_verification(oid, 1),
            VerificationAction::Wait
        ));
        assert_eq!(
            state
                .pending_verification
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [oid]
        );
        let Some(VerificationState::Running { waiting }) = state.verification.get(&oid) else {
            panic!("both obligations must share running verification");
        };
        assert_eq!(waiting.iter().copied().collect::<Vec<_>>(), [3, 1]);
        assert_eq!(waiting.minimum(), 1);
        state.pending_verification.clear();
        state.verification.insert(
            oid,
            VerificationState::Invalid {
                rejection: CacheRejection::Corrupt,
            },
        );
        assert!(matches!(
            state.register_verification(oid, 0),
            VerificationAction::Reject(CacheRejection::Corrupt)
        ));
        assert!(state.pending_verification.is_empty());
        assert!(matches!(
            state.verification.get(&oid),
            Some(VerificationState::Invalid {
                rejection: CacheRejection::Corrupt
            })
        ));
    }

    #[test]
    fn verification_batches_are_bounded_without_waiting_for_a_full_window() {
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a"]);
        let remote_id = handles[0].id();
        let objects = (0..(VERIFICATION_BATCH_SIZE + 3))
            .map(|tag| publish_object(remote_id, (tag).to_le_bytes()[0]))
            .collect::<Vec<_>>();
        let mut state = PipelineState::new(&objects);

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
        let mut state = PipelineState::new(&[] as &[PublishObject]);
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
        let handles: BTreeMap<_, _> = handles
            .into_iter()
            .map(|handle| (handle.id(), handle))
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
        let mut state = PipelineState::new(&objects);
        state.queues[0].1.presence.clear();
        enqueue_upload(&mut state, &handles, &objects, 0, source);

        // Remote `a` is saturated, so its queued upload waits for admission
        // and owns the next opportunity once `a` has room again.
        let held = executor.try_transfer(a, 1).unwrap();
        assert!(state.next_admissible_work(&executor).is_none());
        drop(held);
        assert!(executor.try_transfer(b, 1).is_none());

        executor.cancellation().cancel();
        state.abandon_queued_uploads();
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
        let mut state = PipelineState::new(&objects);
        state.record_error(4, PublishError::Upload(UploadError::Cancelled));
        let queued = |state: &PipelineState| {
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
        let handles = BTreeMap::from([(remote, handles[0].clone())]);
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
        let mut state = PipelineState::new(&objects);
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
            enqueue_upload(&mut state, &handles, &objects, index, source);
        }
        let ready = &state.queues[state.positions[&remote]].1.uploads;
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].index(), 0);
    }

    #[test]
    fn upload_reactivates_a_drained_remote_at_its_original_rotation_position() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remotes, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["a", "b", "c"]);
        let [a, b, c] = [handles[0].id(), handles[1].id(), handles[2].id()];
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::tiny().remote);
        let handles = handles
            .into_iter()
            .map(|handle| (handle.id(), handle))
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
        let mut state = PipelineState::new(&objects);
        for index in [0, 1] {
            assert!(matches!(
                state.next_admissible_work(&executor),
                Some(AdmittedWork::Presence { index: admitted, .. }) if admitted == index
            ));
        }
        let b_position = state.positions[&b];
        assert!(!state.scheduled.contains(&b_position));
        enqueue_upload(&mut state, &handles, &objects, 1, source);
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
        let mut state = PipelineState::new(&objects);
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

        assert_eq!(state.error.as_ref().map(|(index, _)| *index), Some(1));
    }

    #[test]
    fn failed_verification_resolves_earlier_shared_obligations_in_either_completion_order() {
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a"]);
        let objects = (0..4)
            .map(|tag| publish_object(handles[0].id(), tag))
            .collect::<Vec<_>>();
        let error = || PublishError::Upload(UploadError::Cancelled);
        for order in [[3, 2], [2, 3]] {
            let mut state = PipelineState::new(&objects);
            // Presence finished in reverse order; OID 0 is also needed by a
            // later publication, but must survive pruning for obligation 0.
            state.verification.insert(
                objects[0].oid,
                VerificationState::Running {
                    waiting: {
                        let mut waiting = WaitingObligations::new(3);
                        waiting.push(0);
                        waiting
                    },
                },
            );
            state.verification.insert(
                objects[1].oid,
                VerificationState::Running {
                    waiting: WaitingObligations::new(1),
                },
            );
            state.verification.insert(
                objects[2].oid,
                VerificationState::Running {
                    waiting: WaitingObligations::new(2),
                },
            );
            for index in order {
                state.record_error(index, error());
            }
            state.retry_earlier_verification(
                vec![objects[2].oid, objects[1].oid, objects[0].oid],
                2,
            );
            let retry = state.start_verification_batch().unwrap();
            assert_eq!(retry, [objects[1].oid, objects[0].oid]);
            assert_eq!(state.verification_error_index(&retry), 0);
            // The retried batch identifies obligation 1 as failing. OID 0
            // still needs verification, even though it completed presence last.
            state.finish_verification_batch();
            state.record_error(1, error());
            state.retry_earlier_verification(retry, 1);
            assert_eq!(state.start_verification_batch(), Some(vec![objects[0].oid]));
            state.finish_verification_batch();
            state.record_error(0, error());
            assert_eq!(state.error.as_ref().map(|(index, _)| *index), Some(0));
            assert_eq!(state.start_verification_batch(), None);
        }
    }

    #[test]
    fn pipeline_scheduler_alternates_presence_and_upload() {
        let mut queue = RemoteQueues::default();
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
                ..RemoteQueues::default()
            };
            let order = queue.admission_order();
            assert_ne!(order[0], order[1], "both work classes remain admissible");
        }
    }
}
