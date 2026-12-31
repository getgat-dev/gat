//! Operation-scoped, Rayon-independent async remote-I/O execution.
//!
//! Remote `exists`/`reader`/`writer` calls are I/O-bound.
//! [`RemoteExecutor`] owns the admission budgets an operation's remote work
//! shares. That work runs on the process-wide Tokio runtime that `main`
//! already enters for the whole CLI invocation (see
//! [`tokio::runtime::Handle::current`]), rather than on a runtime -- or an
//! OS thread -- per object or remote.
//!
//! Presence has separate semaphore admission. Transfers reserve object slots
//! and payload bytes atomically, with per-remote FIFO queues and rotation across
//! remotes. Coordinators admit work without waiting, spawn what was admitted,
//! and drain it before returning. Local tasks have their own bounded admission.
//!
//! A panic in remote or local work, including one inside a backend library
//! (`opendal`, `hyper`, `SQLite`), is a bug wherever it originates and is never
//! reported as a per-object failure: it resumes on the awaiting coordinator,
//! so the process ends with the panic message, printed once by the thread
//! that panicked, and Rust's panic exit code (101). Blocking work already
//! handed to the blocking pool runs to completion regardless.

use super::limits::{LOCAL_TRANSFER_CONCURRENCY, RemoteConcurrency, RemoteLimits};
use super::remote_catalog::RemoteId;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

mod admission;
mod cancellation;
pub use cancellation::TransferCancellation;

#[derive(Debug, thiserror::Error)]
pub(crate) enum LocalTransferError {
    #[error("local transfer cancelled")]
    Cancelled,
    #[error("local transfer task failed")]
    Task(#[source] tokio::task::JoinError),
}

/// Presence admission cannot be used as evidence of transfer admission.
pub(crate) struct PresenceLease {
    _global: tokio::sync::OwnedSemaphorePermit,
    _remote: tokio::sync::OwnedSemaphorePermit,
}
pub(crate) use admission::TransferLease;

/// Per-remote FIFO queues of jobs addressed by input index. Remotes take
/// turns, so one remote's backlog cannot starve another's work.
pub(crate) struct RemoteQueues<J> {
    /// Only remotes with queued work, in turn order.
    queues: VecDeque<(RemoteId, VecDeque<(usize, J)>)>,
}

impl<J> Default for RemoteQueues<J> {
    fn default() -> Self {
        Self {
            queues: VecDeque::new(),
        }
    }
}

impl<J> RemoteQueues<J> {
    pub(crate) fn push(&mut self, remote: RemoteId, index: usize, job: J) {
        if let Some((_, queue)) = self.queues.iter_mut().find(|(id, _)| *id == remote) {
            queue.push_back((index, job));
        } else {
            self.queues
                .push_back((remote, VecDeque::from([(index, job)])));
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queues.is_empty()
    }

    /// Removes the first queue head that `acquire` grants a lease. Its remote
    /// then waits behind every other one, while refused remotes keep their
    /// turn.
    pub(crate) fn admit_next<L>(
        &mut self,
        mut acquire: impl FnMut(RemoteId, &J) -> Option<L>,
    ) -> Option<(usize, J, L)> {
        for position in 0..self.queues.len() {
            let (id, queue) = &mut self.queues[position];
            let (_, job) = queue.front().expect("only remotes with work are kept");
            let Some(lease) = acquire(*id, job) else {
                continue;
            };
            let (index, job) = queue.pop_front().unwrap();
            let admitted = self.queues.remove(position).unwrap();
            if !admitted.1.is_empty() {
                self.queues.push_back(admitted);
            }
            return Some((index, job, lease));
        }
        None
    }

    /// Drops every job at or past `frontier` and reports each remote left
    /// without work.
    pub(crate) fn retain_before(&mut self, frontier: usize, mut emptied: impl FnMut(RemoteId)) {
        self.queues.retain_mut(|(id, queue)| {
            queue.retain(|(index, _)| *index < frontier);
            if queue.is_empty() {
                emptied(*id);
            }
            !queue.is_empty()
        });
    }
}

/// Transfer jobs waiting for admission. A refused queue head holds its
/// remote's place in the executor's admission order; the queue releases that
/// place once the remote has no job left, or when the queue is dropped.
pub(crate) struct TransferQueue<J> {
    executor: RemoteExecutor,
    queues: RemoteQueues<J>,
}

impl<J> TransferQueue<J> {
    pub(crate) fn new(executor: RemoteExecutor) -> Self {
        Self {
            executor,
            queues: RemoteQueues::default(),
        }
    }

    pub(crate) fn push(&mut self, remote: RemoteId, index: usize, job: J) {
        self.queues.push(remote, index, job);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queues.is_empty()
    }

    /// Starts queue heads until none fits the executor's transfer admission.
    pub(crate) fn admit(
        &mut self,
        bytes: impl Fn(&J) -> usize,
        mut start: impl FnMut(usize, J, TransferLease),
    ) {
        while let Some((index, job, lease)) = self
            .queues
            .admit_next(|id, job| self.executor.try_transfer(id, bytes(job)))
        {
            start(index, job, lease);
        }
    }

    /// Drops every job at or past `frontier`.
    pub(crate) fn retain_before(&mut self, frontier: usize) {
        let executor = &self.executor;
        self.queues
            .retain_before(frontier, |id| executor.forget_transfer_waiter(id));
    }

    /// Drops every job and returns their input indices, in no particular
    /// order.
    pub(crate) fn cancel(&mut self) -> Vec<usize> {
        let mut cancelled = Vec::new();
        for (id, queue) in self.queues.queues.drain(..) {
            cancelled.extend(queue.into_iter().map(|(index, _)| index));
            self.executor.forget_transfer_waiter(id);
        }
        cancelled
    }
}

impl<J> Drop for TransferQueue<J> {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Fair, bounded admission for one operation's remote-I/O work.
/// Distinct from a coordinator's in-flight obligation limit
/// ([`super::limits::TransferLimits::in_flight`]): this bounds
/// *concurrent remote-I/O execution*, not retained obligation metadata.
///
/// Presence uses global and per-remote semaphores; transfers use one
/// [`admission::Admission`] that reserves object slots and payload bytes
/// atomically. Both are session-owned state, built once here and shared by
/// every coordinator across the whole operation, so
/// each `ExecutionLimits.remote.{presence,transfer}` budget bounds the
/// aggregate operation instead of resetting per call.
///
/// A cheap shared handle: coordinators hand clones to the remote futures
/// they spawn, so those futures progress on the runtime independently of the
/// coordinator.
#[derive(Clone)]
pub(crate) struct RemoteExecutor(Arc<ExecutorState>);

impl std::ops::Deref for RemoteExecutor {
    type Target = ExecutorState;

    fn deref(&self) -> &ExecutorState {
        &self.0
    }
}

pub(crate) struct ExecutorState {
    cancellation: TransferCancellation,
    presence: RemoteBudget,
    transfer: Arc<admission::Admission>,
    local: Arc<Semaphore>,
    #[cfg(test)]
    local_submissions: std::sync::atomic::AtomicUsize,
    request_budget: gat_io::RemoteRequestBudget,
}

struct RemoteBudget {
    per_remote_limit: NonZeroUsize,
    global: Arc<Semaphore>,
    per_remote: Mutex<HashMap<RemoteId, Arc<Semaphore>>>,
}

impl RemoteBudget {
    /// `limits.global` bounds jobs across every remote combined;
    /// `limits.per_remote` additionally bounds jobs against any one remote.
    fn new(limits: RemoteConcurrency) -> Self {
        Self {
            per_remote_limit: limits.per_remote,
            global: Arc::new(Semaphore::new(limits.global.get())),
            per_remote: Mutex::new(HashMap::new()),
        }
    }

    /// The session-persistent per-remote [`Semaphore`] for `id`,
    /// built the first time this remote identity is seen and reused for
    /// every later job against it -- see [`RemoteExecutor`] for why this must
    /// outlive any single coordinator.
    fn per_remote_semaphore(&self, id: RemoteId) -> Arc<Semaphore> {
        let mut map = self.per_remote.lock().unwrap();
        Arc::clone(
            map.entry(id)
                .or_insert_with(|| Arc::new(Semaphore::new(self.per_remote_limit.get()))),
        )
    }
}

impl RemoteExecutor {
    /// Overlap one remote operation with one owned local task. Local failure
    /// drops the remote wait; remote failure must still drain the local task.
    pub(crate) async fn overlap_transfer<R, L, E>(
        remote: impl Future<Output = Result<R, E>>,
        local: impl Future<Output = Result<L, E>>,
    ) -> Result<(R, L), E> {
        tokio::pin!(remote, local);
        tokio::select! {
            biased;
            result = &mut remote => {
                let local = local.await;
                Ok((result?, local?))
            }
            result = &mut local => {
                let local = result?;
                Ok((remote.await?, local))
            }
        }
    }

    /// Largest complete payload reservation accepted by transfer admission.
    pub(crate) const fn transfer_buffer_limit() -> usize {
        admission::REMOTE_BYTES
    }

    pub(crate) fn cancellation(&self) -> TransferCancellation {
        self.cancellation.clone()
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    pub(crate) async fn cancellable<F: Future>(&self, future: F) -> Result<F::Output, ()> {
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(()),
            result = future => Ok(result),
        }
    }
    pub(crate) fn try_presence(&self, id: RemoteId) -> Option<PresenceLease> {
        let remote = self
            .presence
            .per_remote_semaphore(id)
            .try_acquire_owned()
            .ok()?;
        let global = self.presence.global.clone().try_acquire_owned().ok()?;
        Some(PresenceLease {
            _global: global,
            _remote: remote,
        })
    }

    pub(crate) fn try_transfer(&self, id: RemoteId, bytes: usize) -> Option<TransferLease> {
        self.transfer.try_acquire(id, bytes)
    }

    pub(crate) fn forget_transfer_waiter(&self, id: RemoteId) {
        self.transfer.forget_waiter(id);
    }
    #[cfg(test)]
    pub(crate) fn new(limits: RemoteLimits) -> Self {
        Self::with_cancellation(limits, TransferCancellation::default())
    }

    pub(crate) fn with_cancellation(
        limits: RemoteLimits,
        cancellation: TransferCancellation,
    ) -> Self {
        let operation_limit = std::cmp::max(limits.presence.global, limits.transfer.global);
        Self(Arc::new(ExecutorState {
            cancellation,
            presence: RemoteBudget::new(limits.presence),
            transfer: admission::Admission::new(limits.transfer),
            local: Arc::new(Semaphore::new(LOCAL_TRANSFER_CONCURRENCY.get())),
            #[cfg(test)]
            local_submissions: std::sync::atomic::AtomicUsize::new(0),
            request_budget: gat_io::RemoteRequestBudget::new(
                operation_limit,
                limits.physical_requests,
            ),
        }))
    }

    pub(crate) fn request_budget(&self) -> gat_io::RemoteRequestBudget {
        self.request_budget.clone()
    }

    /// Cancellation can discard queued work, but never detaches a started task.
    pub(crate) async fn local_transfer<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, LocalTransferError> {
        let permit = self
            .cancellable(self.local.clone().acquire_owned())
            .await
            .map_err(|()| LocalTransferError::Cancelled)?
            .expect("local pool remains open");
        let cancellation = self.cancellation();
        #[cfg(test)]
        self.local_submissions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // The blocking pool can queue an admitted task before executing it.
            if cancellation.is_cancelled() {
                return Err(LocalTransferError::Cancelled);
            }
            Ok(work())
        })
        .await
        .map_err(|error| LocalTransferError::Task(resume_panic(error)))?
    }

    /// Occupies every local worker until the permit drops.
    #[cfg(test)]
    pub(crate) fn hold_local_workers(&self) -> tokio::sync::OwnedSemaphorePermit {
        let workers = u32::try_from(LOCAL_TRANSFER_CONCURRENCY.get()).unwrap();
        self.local.clone().try_acquire_many_owned(workers).unwrap()
    }

    #[cfg(test)]
    pub(crate) fn local_submissions(&self) -> usize {
        self.local_submissions
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Verification work is drained even after cancellation. The permit belongs
    /// to the task, even if its awaiting future is dropped.
    pub(crate) async fn local<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        let permit = self
            .local
            .clone()
            .acquire_owned()
            .await
            .expect("local pool remains open");
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(resume_panic)
    }
}

/// Panics are bugs, not transfer failures: a blocking task's panic resumes
/// on the task that awaited it. Only cancellation, at runtime shutdown,
/// remains an error.
fn resume_panic(error: tokio::task::JoinError) -> tokio::task::JoinError {
    if error.is_panic() {
        std::panic::resume_unwind(error.into_panic());
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Test-only shorthand for a nonzero concurrency bound literal --
    /// every call site below passes a small, obviously-nonzero constant.
    fn nz(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    /// Panics in blocking work are bugs and resume in the awaiting task;
    /// they never become task errors.
    #[test]
    fn blocking_work_panics_resume_in_the_awaiting_task() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let executor = executor(2, 2);
        for local_transfer in [false, true] {
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(async {
                    if local_transfer {
                        drop(executor.local_transfer(|| panic!("blocking bug")).await);
                    } else {
                        drop(executor.local(|| panic!("blocking bug")).await);
                    }
                });
            }))
            .unwrap_err();
            assert_eq!(panicked.downcast_ref::<&str>(), Some(&"blocking bug"));
        }
    }

    fn executor(global: usize, per_remote: usize) -> RemoteExecutor {
        executor_with_limits(global, per_remote, global, per_remote)
    }

    fn executor_with_limits(
        presence_global: usize,
        presence_per_remote: usize,
        transfer_global: usize,
        transfer_per_remote: usize,
    ) -> RemoteExecutor {
        RemoteExecutor::new(RemoteLimits {
            presence: RemoteConcurrency {
                global: nz(presence_global),
                per_remote: nz(presence_per_remote),
            },
            transfer: RemoteConcurrency {
                global: nz(transfer_global),
                per_remote: nz(transfer_per_remote),
            },
            physical_requests: nz(transfer_global),
        })
    }

    /// One real, catalog-backed remote identity per entry in `names`,
    /// keeping the backing tempdir alive for the caller's whole test.
    fn remotes(names: &[&str]) -> (tempfile::TempDir, Vec<RemoteId>) {
        let (dir, handles) = crate::remote_session::test_support::open_handles(names);
        (
            dir,
            handles
                .iter()
                .map(crate::remote_session::RemoteHandle::id)
                .collect(),
        )
    }

    fn with_runtime<T>(f: impl FnOnce() -> T) -> T {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        f()
    }

    #[test]
    fn local_failure_stops_pending_network_without_waiting_for_it() {
        with_runtime(|| {
            tokio::runtime::Handle::current().block_on(async {
                let result = RemoteExecutor::overlap_transfer(
                    std::future::pending::<Result<(), &str>>(),
                    async { Err::<(), _>("local failure") },
                );
                tokio::pin!(result);
                assert_eq!(
                    futures::poll!(&mut result),
                    std::task::Poll::Ready(Err("local failure"))
                );
            });
        });
    }

    #[test]
    fn network_failure_drains_local_work_and_preserves_the_primary_error() {
        with_runtime(|| {
            tokio::runtime::Handle::current().block_on(async {
                let (release, released) = tokio::sync::oneshot::channel();
                let result = RemoteExecutor::overlap_transfer(
                    async { Err::<(), _>("network failure") },
                    async {
                        released.await.unwrap();
                        Err::<(), _>("local failure")
                    },
                );
                tokio::pin!(result);
                assert!(futures::poll!(&mut result).is_pending());
                release.send(()).unwrap();
                assert_eq!(result.await, Err("network failure"));
            });
        });
    }

    #[test]
    fn completed_lookahead_does_not_complete_a_pending_network_operation() {
        with_runtime(|| {
            tokio::runtime::Handle::current().block_on(async {
                let (release, released) = tokio::sync::oneshot::channel();
                let result = RemoteExecutor::overlap_transfer(
                    async {
                        released.await.unwrap();
                        Ok::<_, &str>(42)
                    },
                    async { Ok::<_, &str>(7) },
                );
                tokio::pin!(result);
                assert!(futures::poll!(&mut result).is_pending());
                release.send(()).unwrap();
                assert_eq!(result.await, Ok((42, 7)));
            });
        });
    }

    #[test]
    fn streaming_steps_apply_backpressure_without_parking_local_workers_on_network() {
        with_runtime(|| {
            tokio::runtime::Handle::current().block_on(async {
                for slow_local in [false, true] {
                    let executor = executor(1, 1);
                    let network_calls = AtomicUsize::new(0);
                    let local_calls = Arc::new(AtomicUsize::new(0));
                    let (remote_release, remote_released) = tokio::sync::oneshot::channel();
                    let (local_release, local_released) = std::sync::mpsc::channel();
                    let (started, running) = tokio::sync::oneshot::channel();
                    let (finished, mut finished_local) = tokio::sync::oneshot::channel();
                    let mut remote_released = Some(remote_released);
                    let mut local_released = Some(local_released);
                    let mut started = Some(started);
                    let mut finished = Some(finished);
                    let pipeline = async {
                        for step in 0..2 {
                            let local_calls = Arc::clone(&local_calls);
                            let released = local_released.take();
                            let started = started.take();
                            RemoteExecutor::overlap_transfer(
                                async {
                                    network_calls.fetch_add(1, Ordering::SeqCst);
                                    if step == 0 && !slow_local {
                                        remote_released.take().unwrap().await.unwrap();
                                    }
                                    Ok::<_, ()>(())
                                },
                                async {
                                    executor
                                        .local_transfer(move || {
                                            local_calls.fetch_add(1, Ordering::SeqCst);
                                            if let Some(started) = started {
                                                started.send(()).unwrap();
                                                if slow_local {
                                                    released.unwrap().recv().unwrap();
                                                }
                                            }
                                        })
                                        .await
                                        .unwrap();
                                    if let Some(finished) = finished.take() {
                                        finished.send(()).unwrap();
                                    }
                                    Ok::<_, ()>(())
                                },
                            )
                            .await
                            .unwrap();
                        }
                    };
                    tokio::pin!(pipeline);
                    assert!(futures::poll!(&mut pipeline).is_pending());
                    running.await.unwrap();
                    if !slow_local {
                        // Drive the real blocking-task join to completion while
                        // the network operation remains explicitly held.
                        tokio::select! {
                            () = &mut pipeline => panic!("network gate must stop the pipeline"),
                            result = &mut finished_local => result.unwrap(),
                        }
                    }
                    assert!(futures::poll!(&mut pipeline).is_pending());
                    assert_eq!(network_calls.load(Ordering::SeqCst), 1);
                    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
                    assert_eq!(
                        executor.local.available_permits(),
                        LOCAL_TRANSFER_CONCURRENCY.get() - usize::from(slow_local)
                    );
                    let _ = local_release.send(());
                    let _ = remote_release.send(());
                    pipeline.await;
                    assert_eq!(network_calls.load(Ordering::SeqCst), 2);
                    assert_eq!(local_calls.load(Ordering::SeqCst), 2);
                    assert_eq!(
                        executor.local.available_permits(),
                        LOCAL_TRANSFER_CONCURRENCY.get()
                    );
                }
            });
        });
    }

    #[test]
    fn local_admission_is_shared_and_bounds_started_workers() {
        use futures::StreamExt;

        with_runtime(|| {
            let executor = executor(256, 128);
            tokio::runtime::Handle::current().block_on(async {
                let mut active = futures::stream::FuturesUnordered::new();
                let mut releases = Vec::new();
                let mut arrivals = Vec::new();
                for _ in 0..LOCAL_TRANSFER_CONCURRENCY.get() {
                    let worker = &executor;
                    let (release, released) = std::sync::mpsc::channel();
                    let (started, arrived) = tokio::sync::oneshot::channel();
                    releases.push(release);
                    arrivals.push(arrived);
                    active.push(async move {
                        worker
                            .local_transfer(move || {
                                started.send(()).unwrap();
                                released.recv().unwrap();
                            })
                            .await
                            .unwrap();
                    });
                }
                assert!(futures::poll!(active.next()).is_pending());
                for arrived in arrivals {
                    arrived.await.unwrap();
                }
                assert_eq!(executor.local.available_permits(), 0);
                let queued = executor.local_transfer(|| 9);
                tokio::pin!(queued);
                assert!(futures::poll!(&mut queued).is_pending());
                for release in releases {
                    release.send(()).unwrap();
                }
                while active.next().await.is_some() {}
                assert_eq!(queued.await.unwrap(), 9);
                assert_eq!(
                    executor.local.available_permits(),
                    LOCAL_TRANSFER_CONCURRENCY.get()
                );
            });
        });
    }

    /// Remotes alternate and keep their own order. A remote whose queue
    /// drained starts over behind the remotes still waiting.
    #[test]
    fn remote_queues_take_turns_and_keep_each_remotes_order() {
        let (_dir, ids) = remotes(&["a", "b", "c"]);
        let [a, b, c] = [ids[0], ids[1], ids[2]];
        let mut queues = RemoteQueues::default();
        for (remote, index) in [(b, 0), (b, 1), (a, 2), (c, 3), (b, 4)] {
            queues.push(remote, index, ());
        }
        let mut next = |refused: Option<RemoteId>| {
            queues
                .admit_next(|id, ()| (Some(id) != refused).then_some(()))
                .map(|(index, (), ())| index)
        };
        assert_eq!(next(None), Some(0));
        assert_eq!(next(Some(a)), Some(3), "a refused remote is passed over");
        assert_eq!(next(None), Some(2), "and keeps its turn");
        assert_eq!(next(Some(b)), None);
        queues.push(a, 5, ());
        let rest: Vec<_> = std::iter::from_fn(|| queues.admit_next(|_, ()| Some(())))
            .map(|(index, (), ())| index)
            .collect();
        assert_eq!(rest, [1, 5, 4]);
        assert!(queues.is_empty());
    }

    /// Jobs may be queued in any index order. Only those at or past the
    /// frontier are dropped, and a remote left without any gives up its
    /// admission place.
    #[test]
    fn a_frontier_prunes_out_of_order_jobs_and_releases_emptied_remotes() {
        let executor = executor(1, 1);
        let (_dir, ids) = remotes(&["a", "b", "c"]);
        let [a, b, c] = [ids[0], ids[1], ids[2]];
        let held = executor.try_transfer(c, 1).unwrap();
        let mut queue = TransferQueue::new(executor.clone());
        for (remote, index) in [(b, 6), (a, 5), (a, 1), (a, 3)] {
            queue.push(remote, index, ());
        }
        queue.admit(|()| 1, |_, (), _| panic!("no capacity is free"));
        queue.retain_before(3);
        drop(held);
        let mut started = Vec::new();
        queue.admit(|()| 1, |index, (), _| started.push(index));
        assert_eq!(started, [1]);
        assert!(queue.is_empty());
        assert!(
            executor.try_transfer(c, 1).is_some(),
            "no pruned remote still waits"
        );
    }

    #[test]
    fn cancelled_local_transfer_does_not_wait_for_capacity_or_run_work() {
        with_runtime(|| {
            let executor = executor(1, 1);
            tokio::runtime::Handle::current().block_on(async {
                let held = executor
                    .local
                    .clone()
                    .acquire_many_owned(u32::try_from(LOCAL_TRANSFER_CONCURRENCY.get()).unwrap())
                    .await
                    .unwrap();
                let task = executor.local_transfer(|| panic!("cancelled local work must not run"));
                tokio::pin!(task);
                assert!(futures::poll!(&mut task).is_pending());
                executor.cancellation().cancel();
                assert!(matches!(task.await, Err(LocalTransferError::Cancelled)));
                assert_eq!(executor.local.available_permits(), 0);
                drop(held);
                assert_eq!(
                    executor.local.available_permits(),
                    LOCAL_TRANSFER_CONCURRENCY.get()
                );
            });
        });
    }

    #[test]
    fn cancellation_skips_transfer_work_queued_inside_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let executor = executor(1, 1);
            let (started, running) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                released.recv().unwrap();
            });
            running.await.unwrap();
            let task = executor.local_transfer(|| panic!("queued payload work must not run"));
            tokio::pin!(task);
            assert!(futures::poll!(&mut task).is_pending());
            assert_eq!(
                executor.local.available_permits(),
                LOCAL_TRANSFER_CONCURRENCY.get() - 1
            );
            executor.cancellation().cancel();
            release.send(()).unwrap();
            blocker.await.unwrap();
            assert!(matches!(task.await, Err(LocalTransferError::Cancelled)));
            assert_eq!(
                executor.local.available_permits(),
                LOCAL_TRANSFER_CONCURRENCY.get()
            );
        });
    }

    #[test]
    fn cooperative_cancellation_keeps_local_work_owned_until_completion() {
        with_runtime(|| {
            let executor = executor(1, 1);
            tokio::runtime::Handle::current().block_on(async {
                let (started, running) = tokio::sync::oneshot::channel();
                let (release, released) = std::sync::mpsc::channel();
                let task = executor.local_transfer(move || {
                    started.send(()).unwrap();
                    released.recv().unwrap();
                    42
                });
                tokio::pin!(task);
                assert!(futures::poll!(&mut task).is_pending());
                running.await.unwrap();
                executor.cancellation().cancel();
                assert!(futures::poll!(&mut task).is_pending());
                assert_eq!(
                    executor.local.available_permits(),
                    LOCAL_TRANSFER_CONCURRENCY.get() - 1
                );
                release.send(()).unwrap();
                assert_eq!(task.await.unwrap(), 42);
                assert_eq!(
                    executor.local.available_permits(),
                    LOCAL_TRANSFER_CONCURRENCY.get()
                );
            });
        });
    }

    /// A transfer that owns started local work keeps its transfer capacity
    /// through cancellation until that work completes.
    #[test]
    fn cancellation_keeps_a_transfer_lease_until_started_local_work_completes() {
        with_runtime(|| {
            let executor = executor(1, 1);
            let (_dir, ids) = remotes(&["remote"]);
            let id = ids[0];
            tokio::runtime::Handle::current().block_on(async {
                let lease = executor.try_transfer(id, 1).unwrap();
                let (started, running) = tokio::sync::oneshot::channel();
                let (release, released) = std::sync::mpsc::channel();
                let transfer = async {
                    let _lease = lease;
                    executor
                        .local_transfer(move || {
                            started.send(()).unwrap();
                            released.recv().unwrap();
                            42
                        })
                        .await
                        .unwrap()
                };
                tokio::pin!(transfer);
                assert!(futures::poll!(&mut transfer).is_pending());
                running.await.unwrap();
                executor.cancellation().cancel();
                assert!(futures::poll!(&mut transfer).is_pending());
                assert!(executor.try_transfer(id, 1).is_none());
                release.send(()).unwrap();
                assert_eq!(transfer.await, 42);
                assert!(executor.try_transfer(id, 1).is_some());
            });
        });
    }

    /// Started transfers count against both the global and the per-remote
    /// job budget, and a released lease returns its place.
    #[test]
    fn transfer_admission_bounds_global_and_per_remote_jobs() {
        let executor = executor(3, 2);
        let (_dir, ids) = remotes(&["a", "b", "c"]);
        let first = executor.try_transfer(ids[0], 1).unwrap();
        let second = executor.try_transfer(ids[0], 1).unwrap();
        assert!(
            executor.try_transfer(ids[0], 1).is_none(),
            "the per-remote limit holds while global capacity remains"
        );
        executor.forget_transfer_waiter(ids[0]);
        let third = executor.try_transfer(ids[1], 1).unwrap();
        assert!(
            executor.try_transfer(ids[2], 1).is_none(),
            "the global limit spans every remote"
        );
        drop(first);
        assert!(executor.try_transfer(ids[2], 1).is_some());
        drop((second, third));
    }

    /// Queue heads are admitted round-robin across remotes, so one remote's
    /// backlog cannot starve another remote's work.
    #[test]
    fn transfer_queue_rotates_remotes_so_a_backlog_cannot_starve_another() {
        let executor = executor(2, 2);
        let (_dir, ids) = remotes(&["slow", "fast"]);
        let mut queue = TransferQueue::new(executor);
        for index in 0..4 {
            queue.push(ids[0], index, ());
        }
        queue.push(ids[1], 4, ());
        let mut started = Vec::new();
        queue.admit(|()| 1, |index, (), lease| started.push((index, lease)));
        let mut indices: Vec<_> = started.iter().map(|(index, _)| *index).collect();
        indices.sort_unstable();
        assert_eq!(indices, [0, 4], "the fast remote starts beside the backlog");
    }

    /// Cancelling or dropping a queue that waits for capacity releases its
    /// waiting places, so other remotes are admitted again once capacity frees.
    #[test]
    fn an_abandoned_transfer_queue_releases_its_waiting_places() {
        for cancel in [false, true] {
            let executor = executor(1, 1);
            let (_dir, ids) = remotes(&["a", "b"]);
            let held = executor.try_transfer(ids[0], 1).unwrap();
            let mut queue = TransferQueue::new(executor.clone());
            queue.push(ids[0], 0, ());
            queue.admit(|()| 1, |_, (), _| panic!("no capacity is free"));
            drop(held);
            assert!(
                executor.try_transfer(ids[1], 1).is_none(),
                "the queued head owns the next opportunity"
            );
            executor.forget_transfer_waiter(ids[1]);
            if cancel {
                assert_eq!(queue.cancel(), [0]);
            } else {
                drop(queue);
            }
            assert!(executor.try_transfer(ids[1], 1).is_some());
        }
    }

    /// Presence and transfer admission draw on independent budgets with
    /// their own limits, and a dropped presence lease returns its place.
    #[test]
    fn presence_and_transfer_budgets_are_independent() {
        let executor = executor_with_limits(2, 2, 1, 1);
        let (_dir, ids) = remotes(&["only"]);
        let id = ids[0];
        let transfer = executor.try_transfer(id, 1).unwrap();
        assert!(executor.try_transfer(id, 1).is_none());
        executor.forget_transfer_waiter(id);
        let first = executor.try_presence(id).unwrap();
        let second = executor.try_presence(id).unwrap();
        assert!(executor.try_presence(id).is_none());
        drop(first);
        assert!(executor.try_presence(id).is_some());
        drop((second, transfer));
    }

    /// Presence work cancelled while it waits, by dropping its future,
    /// returns both its per-remote and its global presence permit.
    #[test]
    fn cancelled_presence_work_releases_both_presence_permits() {
        with_runtime(|| {
            let executor = executor_with_limits(1, 1, 1, 1);
            let (_dir, ids) = remotes(&["a", "b"]);
            let [a, b] = [ids[0], ids[1]];
            let lease = executor.try_presence(a).unwrap();
            let (_release, released) = tokio::sync::oneshot::channel::<()>();
            let mut work = Box::pin(async move {
                let _lease = lease;
                let _ = released.await;
            });
            assert!(futures::FutureExt::now_or_never(work.as_mut()).is_none());
            assert!(
                executor.try_presence(a).is_none(),
                "the remote is saturated"
            );
            assert!(
                executor.try_presence(b).is_none(),
                "the operation is saturated"
            );

            drop(work);

            assert!(executor.try_presence(a).is_some());
            assert!(executor.try_presence(b).is_some());
        });
    }

    /// A remote at its presence limit holds no global presence permit, so
    /// it cannot starve other remotes.
    #[test]
    fn a_saturated_remote_never_holds_global_presence_capacity() {
        let executor = executor_with_limits(2, 1, 1, 1);
        let (_dir, ids) = remotes(&["a", "b"]);
        let _a = executor.try_presence(ids[0]).unwrap();
        assert!(executor.try_presence(ids[0]).is_none());
        assert!(executor.try_presence(ids[1]).is_some());
    }
}
