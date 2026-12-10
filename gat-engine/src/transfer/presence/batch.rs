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

pub(crate) enum PresenceGroup {
    Single(AdmittedPresence),
    Batch(Vec<AdmittedPresence>),
}

impl PresenceGroup {
    pub(super) const fn len(&self) -> usize {
        match self {
            Self::Single(_) => 1,
            Self::Batch(entries) => entries.len(),
        }
    }

    pub(super) fn into_entries(self) -> impl Iterator<Item = AdmittedPresence> {
        let (single, batch) = match self {
            Self::Single(entry) => (Some(entry), Vec::new()),
            Self::Batch(entries) => (None, entries),
        };
        single.into_iter().chain(batch)
    }
}

/// Groups admitted entries without allocating for the single-request path.
#[derive(Default)]
pub(crate) struct PresenceGroups(BTreeMap<RemoteId, Vec<AdmittedPresence>>);

impl PresenceGroups {
    pub(crate) fn push(
        &mut self,
        id: RemoteId,
        limit: usize,
        entry: AdmittedPresence,
    ) -> Option<PresenceGroup> {
        if limit == 1 {
            return Some(PresenceGroup::Single(entry));
        }
        let entries = self.0.entry(id).or_default();
        entries.push(entry);
        (entries.len() == limit).then(|| PresenceGroup::Batch(self.0.remove(&id).unwrap()))
    }

    pub(crate) fn remaining(self) -> impl Iterator<Item = (RemoteId, PresenceGroup)> {
        self.0
            .into_iter()
            .map(|(id, entries)| (id, PresenceGroup::Batch(entries)))
    }
}

/// Callers acquire one logical presence lease per entry before grouping. Only
/// metadata capabilities and bounded typed sends run on the admitted worker.
pub fn presence_stream(
    executor: &RemoteExecutor,
    client: gat_io::RemoteClient,
    entries: PresenceGroup,
) -> BoxStream<'_, ProbeResult> {
    let count = entries.len();
    let limit = client.presence_batch_limit();
    assert!(count > 0 && count <= limit);
    if limit == 1 {
        let (index, oid, lease) = entries.into_entries().next().unwrap();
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
    let prepared = PreparedBatch::new(
        count,
        entries.into_entries().map(|(index, oid, lease)| {
            (
                index,
                client
                    .prepare_file_presence(&oid)
                    .expect("file batch capability"),
                lease,
            )
        }),
    );
    file_stream(executor, prepared, gat_io::PreparedFilePresence::check)
}

struct PreparedBatch {
    indices: VecDeque<usize>,
    checks: Vec<gat_io::PreparedFilePresence>,
    leases: Vec<PresenceLease>,
}

impl PreparedBatch {
    fn new(
        count: usize,
        entries: impl Iterator<Item = (usize, gat_io::PreparedFilePresence, PresenceLease)>,
    ) -> Self {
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
    executor: &RemoteExecutor,
    prepared: PreparedBatch,
    mut probe: impl FnMut(gat_io::PreparedFilePresence) -> std::io::Result<bool> + Send + 'static,
) -> BoxStream<'_, ProbeResult> {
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
        PreparedBatch::new(
            count,
            (0..count).map(|index| {
                (
                    index * 3 + 1,
                    handle
                        .client()
                        .prepare_file_presence(&Oid::from_bytes([u8::try_from(index).unwrap(); 32]))
                        .unwrap(),
                    executor.try_presence(handle.id()).unwrap(),
                )
            }),
        )
    }

    #[test]
    fn full_and_partial_batches_use_one_worker_and_keep_aligned_results() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        for count in [1, 7, 128] {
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
                presence_stream(
                    &executor,
                    handles[0].client().clone(),
                    PresenceGroup::Batch(entries),
                )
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
        let mut stream = file_stream(&executor, batch, move |check| {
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
        let mut stream = file_stream(&executor, batch, move |check| {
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

    #[test]
    fn worker_failure_preserves_prior_results_and_marks_remaining_indices() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        let batch = prepared(&executor, &handles[0], 4);
        let mut called = 0;
        let results = runtime.block_on(
            file_stream(&executor, batch, move |check| {
                called += 1;
                assert!(called != 3, "fixture-owned task failure");
                check.check()
            })
            .collect::<Vec<_>>(),
        );
        assert_eq!(
            results.iter().map(|entry| entry.0).collect::<Vec<_>>(),
            [1, 4, 7, 10]
        );
        assert!(
            results[..2]
                .iter()
                .all(|(_, result)| matches!(result, Ok(false)))
        );
        assert!(
            results[2..]
                .iter()
                .all(|(_, result)| matches!(result, Err(PresenceProbeError::Task(_))))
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
            file_stream(&executor, batch, |_| {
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
                    batches.push(file_stream(&executor, batch, move |check| {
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
