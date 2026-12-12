//! Bounded physical grouping underneath per-object semantic admission/results.

use super::PresenceProbeError;
use crate::remote_catalog::RemoteId;
use crate::remote_executor::{LocalTransferError, PresenceLease, RemoteExecutor};
use futures::{FutureExt, StreamExt, future::BoxFuture, stream::BoxStream};
use gat_core::oid::Oid;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

pub(super) type ProbeResult = (usize, Result<bool, PresenceProbeError>);
pub(crate) type AdmittedPresence = (usize, Oid, PresenceLease);

/// Groups admitted entries per remote into physical probe batches of up to
/// that remote's batch limit, across scheduling rounds.
///
/// A streaming coordinator admits obligations one at a time, so flushing
/// partial groups every round would degrade batching to one worker per
/// entry. Instead a partial group waits while the same remote still has a
/// started probe, and starts as soon as it has none: probing stays
/// work-conserving without waiting for a batch to fill.
///
/// Invariant: a remote whose limit is 1 never buffers -- each entry is its
/// own group immediately -- so single-request remotes never wait for a
/// batch to fill.
#[derive(Default)]
pub(crate) struct PresenceGroups(BTreeMap<RemoteId, RemoteGroup>);

#[derive(Default)]
struct RemoteGroup {
    buffered: Vec<AdmittedPresence>,
    /// Started entries whose outcome has not been reported yet.
    started: usize,
}

impl PresenceGroups {
    /// Adds `entry` and returns the group it completes, if any: exactly when
    /// the remote's buffered entries reach `limit`. A returned group counts
    /// as started.
    pub(crate) fn push(
        &mut self,
        id: RemoteId,
        limit: usize,
        entry: AdmittedPresence,
    ) -> Option<Vec<AdmittedPresence>> {
        let group = self.0.entry(id).or_default();
        if limit == 1 {
            group.started += 1;
            return Some(vec![entry]);
        }
        group.buffered.push(entry);
        (group.buffered.len() == limit).then(|| group.start())
    }

    /// Starts each partial group whose remote has no started entry left, in
    /// [`RemoteId`] order.
    pub(crate) fn start_idle(&mut self) -> impl Iterator<Item = (RemoteId, Vec<AdmittedPresence>)> {
        self.0.iter_mut().filter_map(|(id, group)| {
            (group.started == 0 && !group.buffered.is_empty()).then(|| (*id, group.start()))
        })
    }

    /// Records one reported outcome of a started entry for `id`.
    pub(crate) fn finished(&mut self, id: RemoteId) {
        let group = self
            .0
            .get_mut(&id)
            .expect("a started presence entry has a group");
        group.started -= 1;
        // start_idle scans this map every scheduling round. Keep it bounded
        // by admitted entries, even across a long walk of distinct remotes.
        if group.started == 0 && group.buffered.is_empty() {
            self.0.remove(&id);
        }
    }

    /// Releases the admission of buffered entries at or after `frontier`.
    pub(crate) fn retain_before(&mut self, frontier: usize) {
        self.0.retain(|_, group| {
            group.buffered.retain(|(index, _, _)| *index < frontier);
            group.started != 0 || !group.buffered.is_empty()
        });
    }

    /// Releases the admission of every buffered entry.
    pub(crate) fn clear_buffered(&mut self) {
        self.retain_before(0);
    }

    #[cfg(test)]
    pub(crate) fn mark_started_for_test(&mut self, id: RemoteId) {
        self.0.entry(id).or_default().started += 1;
    }

    pub(crate) fn has_buffered(&self) -> bool {
        self.0.values().any(|group| !group.buffered.is_empty())
    }
}

impl RemoteGroup {
    fn start(&mut self) -> Vec<AdmittedPresence> {
        self.started += self.buffered.len();
        std::mem::take(&mut self.buffered)
    }
}

/// Callers acquire one logical presence lease per entry before grouping. Only
/// metadata capabilities and bounded typed sends run on the admitted worker.
pub fn presence_stream(
    executor: RemoteExecutor,
    client: gat_io::RemoteClient,
    entries: Vec<AdmittedPresence>,
) -> BoxStream<'static, ProbeResult> {
    let limit = client.presence_batch_limit();
    assert!(!entries.is_empty() && entries.len() <= limit);
    if limit == 1 {
        let (index, oid, lease) = entries.into_iter().next().unwrap();
        return async move {
            let _lease = lease;
            (
                index,
                match executor.cancellable(client.contains_object(&oid)).await {
                    Ok(result) => result.map_err(PresenceProbeError::Remote),
                    Err(()) => Err(PresenceProbeError::Cancelled),
                },
            )
        }
        .into_stream()
        .boxed();
    }
    let prepared = PreparedBatch::new(entries.into_iter().map(|(index, oid, lease)| {
        (
            index,
            client
                .prepare_file_presence(&oid)
                .expect("file batch capability"),
            lease,
        )
    }));
    file_stream(executor, prepared, gat_io::PreparedFilePresence::check)
}

struct PreparedBatch {
    indices: VecDeque<usize>,
    checks: Vec<gat_io::PreparedFilePresence>,
    leases: Vec<PresenceLease>,
}

impl PreparedBatch {
    fn new(
        entries: impl ExactSizeIterator<Item = (usize, gat_io::PreparedFilePresence, PresenceLease)>,
    ) -> Self {
        let count = entries.len();
        let mut batch = Self {
            indices: VecDeque::with_capacity(count),
            checks: Vec::with_capacity(count),
            leases: Vec::with_capacity(count),
        };
        for (index, check, lease) in entries {
            batch.indices.push_back(index);
            batch.checks.push(check);
            batch.leases.push(lease);
        }
        batch
    }
}

fn file_stream(
    executor: RemoteExecutor,
    prepared: PreparedBatch,
    mut probe: impl FnMut(gat_io::PreparedFilePresence) -> std::io::Result<bool> + Send + 'static,
) -> BoxStream<'static, ProbeResult> {
    // At most one send per admitted entry: try_send never waits for the reader,
    // including when no results have been consumed yet.
    let PreparedBatch {
        indices,
        checks,
        leases,
    } = prepared;
    let (sender, receiver) = tokio::sync::mpsc::channel(checks.len());
    // Both owners retain admission: dropping the stream cannot release a
    // running worker's leases, and worker completion cannot admit fragmented
    // replacement batches before the final result is delivered.
    let leases = Arc::new(leases);
    let worker_leases = leases.clone();
    let cancellation = executor.cancellation();
    let work = async move {
        executor
            .local_transfer(move || {
                let _leases = worker_leases;
                for check in checks {
                    let result = if cancellation.is_cancelled() {
                        Err(PresenceProbeError::Cancelled)
                    } else {
                        probe(check).map_err(PresenceProbeError::File)
                    };
                    if sender.try_send(result).is_err() {
                        break;
                    }
                }
            })
            .await
    }
    .boxed();
    FileBatch {
        indices,
        receiver,
        work: WorkerState::Running(work),
        leases: Some(leases),
    }
    .into_stream()
}

enum Failure {
    Cancelled,
    Task(Arc<tokio::task::JoinError>),
}

enum WorkerState<'a> {
    Running(BoxFuture<'a, Result<(), LocalTransferError>>),
    Finished(Result<(), Failure>),
}

struct FileBatch<'a> {
    indices: VecDeque<usize>,
    receiver: tokio::sync::mpsc::Receiver<Result<bool, PresenceProbeError>>,
    work: WorkerState<'a>,
    leases: Option<Arc<Vec<PresenceLease>>>,
}

impl<'a> FileBatch<'a> {
    fn completed(&mut self, result: Result<(), LocalTransferError>) {
        self.work = WorkerState::Finished(result.map_err(|error| match error {
            LocalTransferError::Cancelled => Failure::Cancelled,
            LocalTransferError::Task(source) => Failure::Task(Arc::new(source)),
        }));
    }

    async fn next(&mut self) -> Option<ProbeResult> {
        let index = *self.indices.front()?;
        let message = loop {
            let WorkerState::Running(work) = &mut self.work else {
                break self.receiver.recv().await;
            };
            tokio::select! {
                message = self.receiver.recv() => break message,
                result = work => self.completed(result),
            }
        };
        // Earlier completions may be reported while later metadata is blocked.
        // The final completion, or a closed channel, must drain started work.
        if (message.is_none() || self.indices.len() == 1)
            && let WorkerState::Running(work) = &mut self.work
        {
            let result = work.await;
            self.completed(result);
        }
        self.indices.pop_front();
        if self.indices.is_empty() {
            self.leases.take();
        }
        Some((
            index,
            message.unwrap_or_else(|| {
                Err(match &self.work {
                    WorkerState::Finished(Err(Failure::Cancelled)) => PresenceProbeError::Cancelled,
                    WorkerState::Finished(Err(Failure::Task(source))) => {
                        PresenceProbeError::Task(source.clone())
                    }
                    _ => PresenceProbeError::Incomplete,
                })
            }),
        ))
    }

    fn into_stream(self) -> BoxStream<'a, ProbeResult> {
        futures::stream::unfold(self, |mut batch| async move {
            batch.next().await.map(|result| (result, batch))
        })
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_session::RemoteHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn prepared(executor: &RemoteExecutor, handle: &RemoteHandle, count: usize) -> PreparedBatch {
        PreparedBatch::new((0..count).map(|index| {
            (
                index * 3 + 1,
                handle
                    .client()
                    .prepare_file_presence(&Oid::from_bytes([u8::try_from(index).unwrap(); 32]))
                    .unwrap(),
                executor.try_presence(handle.id()).unwrap(),
            )
        }))
    }

    fn admitted(executor: &RemoteExecutor, id: RemoteId, index: usize) -> AdmittedPresence {
        (
            index,
            Oid::from_bytes([u8::try_from(index).unwrap(); 32]),
            executor.try_presence(id).unwrap(),
        )
    }

    fn indices(group: &[AdmittedPresence]) -> Vec<usize> {
        group.iter().map(|(index, _, _)| *index).collect()
    }

    #[test]
    fn a_single_request_remote_never_buffers() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let id = handles[0].id();
        let mut groups = PresenceGroups::default();
        for index in 0..3 {
            let group = groups.push(id, 1, admitted(&executor, id, index)).unwrap();
            assert_eq!(indices(&group), [index]);
        }
        assert!(!groups.has_buffered());
    }

    #[test]
    fn only_remotes_with_live_entries_participate_in_idle_scans() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["a", "b"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let (a, b) = (handles[0].id(), handles[1].id());
        let mut groups = PresenceGroups::default();
        for index in 0..2 {
            groups.push(a, 2, admitted(&executor, a, index));
        }
        groups.push(b, 2, admitted(&executor, b, 2));
        groups.finished(a);
        groups.retain_before(2);
        assert_eq!(groups.0.len(), 1);
        groups.finished(a);
        assert!(groups.0.is_empty());
        groups.push(a, 2, admitted(&executor, a, 3));
        assert_eq!(groups.start_idle().count(), 1);
        groups.finished(a);
        assert!(groups.0.is_empty());
    }

    #[test]
    fn a_batch_is_emitted_exactly_when_it_reaches_the_limit() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let id = handles[0].id();
        let mut groups = PresenceGroups::default();
        assert!(groups.push(id, 3, admitted(&executor, id, 0)).is_none());
        assert!(groups.push(id, 3, admitted(&executor, id, 1)).is_none());
        let full = groups.push(id, 3, admitted(&executor, id, 2)).unwrap();
        assert_eq!(indices(&full), [0, 1, 2]);
        assert!(groups.push(id, 3, admitted(&executor, id, 3)).is_none());
        assert!(groups.has_buffered());
    }

    #[test]
    fn a_partial_group_waits_until_its_remote_has_no_started_entry() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let id = handles[0].id();
        let mut groups = PresenceGroups::default();
        assert!(groups.push(id, 8, admitted(&executor, id, 0)).is_none());
        let first: Vec<_> = groups.start_idle().collect();
        assert_eq!(first.len(), 1);
        assert_eq!(indices(&first[0].1), [0]);
        // While entry 0 runs, later entries accumulate instead of starting.
        for index in 1..4 {
            assert!(groups.push(id, 8, admitted(&executor, id, index)).is_none());
            assert_eq!(groups.start_idle().count(), 0);
        }
        groups.finished(id);
        let next: Vec<_> = groups.start_idle().collect();
        assert_eq!(indices(&next[0].1), [1, 2, 3]);
        assert!(!groups.has_buffered());
    }

    #[test]
    fn pruning_releases_buffered_admission_at_and_after_the_frontier() {
        let (_remote, handles) = crate::remote_session::test_support::open_handles(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let id = handles[0].id();
        let mut groups = PresenceGroups::default();
        for index in 0..4 {
            assert!(groups.push(id, 8, admitted(&executor, id, index)).is_none());
        }
        groups.retain_before(2);
        let kept: Vec<_> = groups.start_idle().collect();
        assert_eq!(indices(&kept[0].1), [0, 1]);
        groups.clear_buffered();
        assert!(!groups.has_buffered());
    }

    #[test]
    fn idle_partial_groups_start_once_per_remote_in_remote_id_order() {
        let (_remotes, handles) =
            crate::remote_session::test_support::open_handles(&["a", "b", "c"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let mut ids: Vec<_> = handles.iter().map(RemoteHandle::id).collect();
        let mut groups = PresenceGroups::default();
        // Interleave pushes in reverse id order; leftovers still sort by id.
        for (index, id) in ids.iter().rev().cycle().take(5).enumerate() {
            assert!(
                groups
                    .push(*id, 8, admitted(&executor, *id, index))
                    .is_none()
            );
        }
        ids.sort();
        let leftovers: Vec<_> = groups
            .start_idle()
            .map(|(id, group)| (id, indices(&group)))
            .collect();
        assert_eq!(
            leftovers.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ids,
            "each remote is emitted once, in RemoteId order"
        );
        assert_eq!(
            leftovers
                .iter()
                .map(|(_, group)| group.len())
                .sum::<usize>(),
            5
        );
    }

    #[test]
    fn full_and_partial_batches_use_one_worker_and_keep_aligned_results() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        for count in [1, 7, handles[0].client().presence_batch_limit()] {
            let entries = (0..count)
                .map(|index| {
                    (
                        index * 3 + 1,
                        Oid::from_bytes([u8::try_from(index).unwrap(); 32]),
                        executor.try_presence(handles[0].id()).unwrap(),
                    )
                })
                .collect();
            let before = executor.local_submissions();
            let results = runtime.block_on(
                presence_stream(executor.clone(), handles[0].client().clone(), entries)
                    .collect::<Vec<_>>(),
            );
            assert_eq!(results.len(), count);
            for (index, (actual, result)) in results.into_iter().enumerate() {
                assert_eq!(actual, index * 3 + 1);
                assert!(!result.unwrap());
            }
            assert_eq!(executor.local_submissions() - before, 1);
            assert!(executor.try_presence(handles[0].id()).is_some());
        }
    }

    #[test]
    fn reports_before_a_later_check_finishes_and_cancellation_skips_unstarted_entries() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let batch = prepared(&executor, &handles[0], 128);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let (started, running) = tokio::sync::oneshot::channel();
        let mut started = Some(started);
        let (release, released) = std::sync::mpsc::channel();
        let mut stream = file_stream(executor.clone(), batch, move |check| {
            if observed.fetch_add(1, Ordering::Relaxed) == 1 {
                started.take().unwrap().send(()).unwrap();
                let _ = released.recv();
            }
            check.check()
        });
        runtime.block_on(async {
            assert_eq!(stream.next().await.unwrap().0, 1);
            running.await.unwrap();
            assert!(
                executor.try_presence(handles[0].id()).is_none(),
                "batch owns every logical lease until drained"
            );
            executor.cancellation().cancel();
            assert!(
                futures::poll!(stream.next()).is_pending(),
                "started metadata still drains"
            );
            release.send(()).unwrap();
            let rest = stream.collect::<Vec<_>>().await;
            assert_eq!(rest.len(), 127);
            assert!(!rest[0].1.as_ref().unwrap());
            assert!(
                rest[1..]
                    .iter()
                    .all(|(_, result)| matches!(result, Err(PresenceProbeError::Cancelled)))
            );
        });
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(executor.try_presence(handles[0].id()).is_some());
    }

    #[test]
    fn dropping_stream_retains_running_worker_admission() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let batch = prepared(&executor, &handles[0], 128);
        let (started, running) = tokio::sync::oneshot::channel();
        let mut started = Some(started);
        let (release, released) = std::sync::mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let mut stream = file_stream(executor.clone(), batch, move |check| {
            if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                started.take().unwrap().send(()).unwrap();
                let _ = released.recv();
            }
            check.check()
        });
        runtime.block_on(async {
            assert!(futures::poll!(stream.next()).is_pending());
            running.await.unwrap();
            drop(stream);
            assert!(executor.try_presence(handles[0].id()).is_none());
            release.send(()).unwrap();
        });
        drop(entered);
        // Runtime shutdown joins the blocking worker before checking release.
        drop(runtime);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let _reusable = prepared(&executor, &handles[0], 128);
    }

    /// A panic in the blocking worker is a bug: it resumes in the caller
    /// instead of becoming a presence failure, and the batch's presence
    /// leases are still released.
    #[test]
    fn a_worker_panic_resumes_in_the_caller_and_releases_leases() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let batch = prepared(&executor, &handles[0], 4);
        let mut called = 0;
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(
                file_stream(executor.clone(), batch, move |check| {
                    called += 1;
                    assert!(called != 3, "fixture-owned task failure");
                    check.check()
                })
                .collect::<Vec<_>>(),
            )
        }))
        .unwrap_err();
        assert_eq!(
            panicked.downcast_ref::<&str>(),
            Some(&"fixture-owned task failure")
        );
        assert!(executor.try_presence(handles[0].id()).is_some());
    }

    #[test]
    fn cancellation_before_admission_reports_each_entry_without_a_worker() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let batch = prepared(&executor, &handles[0], 7);
        executor.cancellation().cancel();
        let results = runtime.block_on(
            file_stream(executor.clone(), batch, |_| {
                panic!("cancelled check must not start")
            })
            .collect::<Vec<_>>(),
        );
        assert_eq!(results.len(), 7);
        assert!(
            results
                .iter()
                .all(|(_, result)| matches!(result, Err(PresenceProbeError::Cancelled)))
        );
        assert_eq!(executor.local_submissions(), 0);
    }

    #[test]
    fn two_remotes_share_local_capacity_and_cancel_queued_batches_without_work() {
        use crate::limits::LOCAL_TRANSFER_CONCURRENCY;

        for cancel in [false, true] {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let (_remote, handles) =
                crate::remote_session::test_support::open_handles_on_current_runtime(&[
                    "first", "second",
                ]);
            let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
            runtime.block_on(async {
                // Occupy the same local admission used by transfers and network
                // cache work. Barriers, not elapsed time, establish saturation.
                let mut active = futures::stream::FuturesUnordered::new();
                let mut releases = Vec::new();
                let mut arrivals = Vec::new();
                for _ in 0..LOCAL_TRANSFER_CONCURRENCY.get() {
                    let (release, released) = std::sync::mpsc::channel();
                    let (started, arrived) = tokio::sync::oneshot::channel();
                    releases.push(release);
                    arrivals.push(arrived);
                    active.push(executor.local_transfer(move || {
                        started.send(()).unwrap();
                        let _ = released.recv();
                    }));
                }
                assert!(futures::poll!(active.next()).is_pending());
                for arrived in arrivals {
                    arrived.await.unwrap();
                }
                assert_eq!(
                    executor.local_submissions(),
                    LOCAL_TRANSFER_CONCURRENCY.get()
                );

                let calls = Arc::new(AtomicUsize::new(0));
                let mut batches = futures::stream::SelectAll::new();
                for handle in &handles {
                    let batch = prepared(&executor, handle, 128);
                    let calls = calls.clone();
                    batches.push(file_stream(executor.clone(), batch, move |check| {
                        calls.fetch_add(1, Ordering::Relaxed);
                        check.check()
                    }));
                }
                assert!(futures::poll!(batches.next()).is_pending());
                assert_eq!(
                    executor.local_submissions(),
                    LOCAL_TRANSFER_CONCURRENCY.get()
                );
                assert_eq!(calls.load(Ordering::Relaxed), 0);
                for handle in &handles {
                    assert!(executor.try_presence(handle.id()).is_none());
                }
                if cancel {
                    executor.cancellation().cancel();
                    let results = batches.by_ref().collect::<Vec<_>>().await;
                    assert_eq!(results.len(), 256);
                    assert!(
                        results.iter().all(|(_, result)| matches!(
                            result,
                            Err(PresenceProbeError::Cancelled)
                        ))
                    );
                    assert_eq!(
                        executor.local_submissions(),
                        LOCAL_TRANSFER_CONCURRENCY.get()
                    );
                    assert_eq!(calls.load(Ordering::Relaxed), 0);
                }
                for release in releases {
                    release.send(()).unwrap();
                }
                while let Some(result) = active.next().await {
                    result.unwrap();
                }
                if !cancel {
                    let results = batches.collect::<Vec<_>>().await;
                    assert_eq!(results.len(), 256);
                    assert!(
                        results
                            .iter()
                            .all(|(_, result)| matches!(result, Ok(false)))
                    );
                    assert_eq!(
                        executor.local_submissions(),
                        LOCAL_TRANSFER_CONCURRENCY.get() + 2
                    );
                    assert_eq!(calls.load(Ordering::Relaxed), 256);
                }
                for handle in &handles {
                    // Every logical permit, not just one, is reusable.
                    let _entries = prepared(&executor, handle, 128);
                }
            });
        }
    }
}
