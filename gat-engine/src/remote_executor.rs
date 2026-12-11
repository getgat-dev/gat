//! Operation-scoped, Rayon-independent async remote-I/O execution.
//!
//! Remote `exists`/`reader`/`writer` calls are I/O-bound.
//! [`RemoteExecutor`] drives
//! job futures cooperatively on the process-wide Tokio runtime that
//! `main` already enters for the whole CLI invocation (see
//! [`tokio::runtime::Handle::current`]) via [`tokio::runtime::Handle::block_on`],
//! rather than spawning a runtime -- or an OS thread -- per object or
//! remote.
//!
//! Presence has separate semaphore admission. Transfers reserve object slots
//! and payload bytes atomically, with per-remote FIFO queues and rotation across
//! remotes. Completion-driven dispatch retains input-aligned results and drains
//! started work before returning. Local tasks have their own bounded admission.
//!
//! A panic in remote or local work, including one inside a backend library
//! (`opendal`, `hyper`, `SQLite`), is a bug wherever it originates and is never
//! reported as a per-object failure: it resumes on the awaiting coordinator,
//! so the process ends with the panic message, printed once by the thread
//! that panicked, and Rust's panic exit code (101). Blocking work already
//! handed to the blocking pool runs to completion regardless.

#![allow(
    clippy::future_not_send,
    reason = "The coordinator polls these futures locally with block_on; only spawned work requires Send"
)]

use super::limits::{LOCAL_TRANSFER_CONCURRENCY, RemoteConcurrency, RemoteLimits};
use super::remote_catalog::RemoteId;
use super::remote_session::RemoteHandle;
use std::collections::HashMap;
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

/// One remote-I/O job bundled with the exact opened [`RemoteHandle`] whose
/// scheduling budget it must acquire and whose operator it must use. Carrying
/// the handle itself means the
/// dispatcher and the job body always agree on identity/operator by
/// construction.
pub(crate) struct RemoteJob<T> {
    pub(crate) handle: RemoteHandle,
    pub(crate) payload: T,
}

impl<T> RemoteJob<T> {
    pub(crate) const fn new(handle: RemoteHandle, payload: T) -> Self {
        Self { handle, payload }
    }
}

/// Coordinator-only observation; never runs in a transfer worker.
pub(crate) trait TransferObserver<R> {
    fn completed(&mut self, _index: usize, _result: &R) {}
    fn flush(&mut self) {}
    async fn refresh(&mut self) {
        std::future::pending::<()>().await;
    }
}
impl<R> TransferObserver<R> for () {}

/// Per-remote FIFO queues of transfer jobs addressed by input index,
/// admitted round-robin across remotes as transfer capacity allows. Each
/// remote's jobs must be pushed in increasing index order.
pub(crate) struct TransferQueue<J> {
    /// Only remotes with queued work; drained queues are retired so
    /// admission scans pending remotes only.
    queues: Vec<(RemoteId, std::collections::VecDeque<(usize, J)>)>,
}

impl<J> Default for TransferQueue<J> {
    fn default() -> Self {
        Self { queues: Vec::new() }
    }
}

impl<J> TransferQueue<J> {
    pub(crate) fn push(&mut self, remote: RemoteId, index: usize, job: J) {
        if let Some((_, queue)) = self.queues.iter_mut().find(|(id, _)| *id == remote) {
            debug_assert!(queue.back().is_none_or(|(last, _)| *last < index));
            queue.push_back((index, job));
        } else {
            self.queues
                .push((remote, std::collections::VecDeque::from([(index, job)])));
        }
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.queues.is_empty()
    }

    /// Starts queue heads round-robin until no head fits the executor's
    /// transfer admission. A remote whose head is at or beyond `frontier`
    /// drops its whole queue and its admission place.
    pub(crate) fn admit(
        &mut self,
        executor: &RemoteExecutor,
        frontier: usize,
        bytes: impl Fn(&usize, &J) -> usize,
        mut start: impl FnMut(usize, J, TransferLease),
    ) {
        loop {
            let mut admitted = false;
            for (id, queue) in &mut self.queues {
                let Some((index, job)) = queue.front() else {
                    continue;
                };
                if *index >= frontier {
                    // `push` keeps every queue in increasing index order, so
                    // the rest of this queue is past the frontier as well.
                    queue.clear();
                    executor.transfer.forget_waiter(*id);
                    continue;
                }
                let Some(lease) = executor.transfer.try_acquire(*id, bytes(index, job)) else {
                    continue;
                };
                let (index, job) = queue.pop_front().unwrap();
                start(index, job, lease);
                admitted = true;
            }
            self.queues.retain(|(_, queue)| !queue.is_empty());
            if !admitted {
                break;
            }
        }
    }

    /// Removes every queued job, in no particular order, and releases each
    /// remote's admission place.
    pub(crate) fn cancel(&mut self, executor: &RemoteExecutor) -> Vec<(usize, J)> {
        let mut cancelled = Vec::new();
        for (id, queue) in self.queues.drain(..) {
            cancelled.extend(queue);
            executor.transfer.forget_waiter(id);
        }
        cancelled
    }
}

/// Fair, bounded async dispatcher for one operation's remote-I/O jobs.
/// Distinct from a coordinator's in-flight obligation limit
/// ([`super::limits::TransferLimits::in_flight`]): this bounds
/// *concurrent remote-I/O execution*, not retained obligation metadata.
///
/// Presence uses global and per-remote semaphores; transfers use one
/// [`admission::Admission`] that reserves object slots and payload bytes
/// atomically. Both are session-owned state, built once here and shared by
/// every coordinator and single admission across the whole operation, so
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

    /// Waits for a per-remote and then a global presence permit. A waiter
    /// blocked on a saturated remote never holds a global permit, so that
    /// remote's backlog cannot starve other remotes.
    #[cfg(test)]
    async fn acquire_presence(&self, id: RemoteId) -> Result<PresenceLease, ()> {
        let remote = self
            .cancellable(self.presence.per_remote_semaphore(id).acquire_owned())
            .await?
            .expect("presence budget remains open");
        let global = self
            .cancellable(self.presence.global.clone().acquire_owned())
            .await?
            .expect("presence budget remains open");
        Ok(PresenceLease {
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

    /// Runs every job, returning results in input order. Only admitted jobs
    /// become futures; remote queues remain ordinary indices.
    #[cfg(test)]
    pub(crate) fn run_all<T, F, Fut, R>(&self, jobs: &[RemoteJob<T>], job: F) -> Vec<R>
    where
        F: Fn(&RemoteHandle, &T) -> Fut,
        Fut: Future<Output = R>,
    {
        if jobs.is_empty() {
            return Vec::new();
        }
        tokio::runtime::Handle::current().block_on(self.run_all_async(jobs, job))
    }

    #[cfg(test)]
    async fn run_all_async<T, F, Fut, R>(&self, jobs: &[RemoteJob<T>], job: F) -> Vec<R>
    where
        F: Fn(&RemoteHandle, &T) -> Fut,
        Fut: Future<Output = R>,
    {
        self.run_collected(
            jobs,
            job,
            || unreachable!("test executors are not cancelled"),
            &mut (),
        )
        .await
    }

    /// [`Self::run_transfers`] with results collected in input order.
    #[cfg(test)]
    async fn run_collected<T, F, Fut, R>(
        &self,
        jobs: &[RemoteJob<T>],
        job: F,
        cancelled: impl Fn() -> R,
        observer: &mut impl TransferObserver<R>,
    ) -> Vec<R>
    where
        F: Fn(&RemoteHandle, &T) -> Fut,
        Fut: Future<Output = R>,
    {
        let mut results: Vec<Option<R>> = (0..jobs.len()).map(|_| None).collect();
        self.run_transfers(jobs, job, cancelled, observer, |index, result| {
            results[index] = Some(result);
        })
        .await;
        results
            .into_iter()
            .map(|result| result.expect("every job completes or is cancelled"))
            .collect()
    }

    /// Receives every job on the existing runtime, best-effort: a failure
    /// never stops later jobs. Cancellation leaves queued jobs unstarted with
    /// `cancelled()` as their result, while started jobs run to completion,
    /// so every job hands exactly one result to `sink` as it arrives.
    pub(crate) fn run_best_effort<T, F, Fut, R, E>(
        &self,
        jobs: &[RemoteJob<T>],
        job: F,
        cancelled: impl Fn() -> E,
        observer: &mut impl TransferObserver<Result<R, E>>,
        sink: impl FnMut(usize, Result<R, E>),
    ) where
        F: Fn(&RemoteHandle, &T) -> Fut,
        Fut: Future<Output = Result<R, E>>,
    {
        tokio::runtime::Handle::current().block_on(self.run_transfers(
            jobs,
            job,
            || Err(cancelled()),
            observer,
            sink,
        ));
    }

    /// Runs `jobs` through one [`TransferQueue`], handing each result to
    /// `sink` as it arrives. After cancellation, queued jobs never start and
    /// take `cancelled()` as their result.
    async fn run_transfers<T, F, Fut, R>(
        &self,
        jobs: &[RemoteJob<T>],
        job: F,
        cancelled: impl Fn() -> R,
        observer: &mut impl TransferObserver<R>,
        mut sink: impl FnMut(usize, R),
    ) where
        F: Fn(&RemoteHandle, &T) -> Fut,
        Fut: Future<Output = R>,
    {
        use futures::{StreamExt, stream::FuturesUnordered};
        let mut queue = TransferQueue::default();
        for (index, job) in jobs.iter().enumerate() {
            queue.push(job.handle.id(), index, ());
        }
        let mut active = FuturesUnordered::new();
        loop {
            let changed = self.transfer.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.is_cancelled() {
                for (index, ()) in queue.cancel(self) {
                    let result = cancelled();
                    observer.completed(index, &result);
                    sink(index, result);
                }
            }
            queue.admit(
                self,
                usize::MAX,
                |&index, ()| jobs[index].handle.client().download_buffer_bytes(),
                |index, (), lease| {
                    let future = job(&jobs[index].handle, &jobs[index].payload);
                    active.push(async move {
                        let _lease = lease;
                        (index, future.await)
                    });
                },
            );
            let completed = tokio::select! {
                biased;
                () = self.cancellation.cancelled(), if !self.is_cancelled() => continue,
                () = observer.refresh() => continue,
                completed = active.next() => completed,
            };
            if let Some((index, result)) = completed {
                observer.completed(index, &result);
                sink(index, result);
            } else if queue.is_empty() {
                break;
            } else {
                // Another coordinator can own capacity from this operation.
                tokio::select! {
                    () = observer.refresh() => {},
                    () = changed => {},
                    () = self.cancellation.cancelled() => {},
                }
            }
        }
        observer.flush();
    }

    #[cfg(test)]
    async fn run_presence_one<T, F, Fut, R>(&self, job: &RemoteJob<T>, f: F) -> R
    where
        F: FnOnce(&RemoteHandle, &T) -> Fut,
        Fut: Future<Output = R>,
    {
        let _lease = self
            .acquire_presence(job.handle.id())
            .await
            .expect("test executor is not cancelled");
        f(&job.handle, &job.payload).await
    }

    #[cfg(test)]
    async fn run_transfer_one<T, F, Fut, R>(&self, job: &RemoteJob<T>, f: F) -> R
    where
        F: FnOnce(&RemoteHandle, &T) -> Fut,
        Fut: Future<Output = R>,
    {
        self.run_transfer_buffered(job, 0, f).await
    }

    #[cfg(test)]
    async fn run_transfer_buffered<T, F, Fut, R>(&self, job: &RemoteJob<T>, bytes: usize, f: F) -> R
    where
        F: FnOnce(&RemoteHandle, &T) -> Fut,
        Fut: Future<Output = R>,
    {
        let _lease = self.transfer.acquire(job.handle.id(), bytes).await;
        f(&job.handle, &job.payload).await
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
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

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

    /// Builds one real, catalog-backed [`RemoteHandle`] per entry in
    /// `names` (opened through [`crate::remote_session`]'s own
    /// `open_handle`, never a hand-built struct literal) bundled with its
    /// index as payload, keeping the backing tempdir alive for the
    /// caller's whole test.
    fn remotes(names: &[&str]) -> (tempfile::TempDir, Vec<RemoteJob<usize>>) {
        let (dir, handles) = crate::remote_session::test_support::open_handles(names);
        let jobs = handles
            .into_iter()
            .enumerate()
            .map(|(i, handle)| RemoteJob::new(handle, i))
            .collect();
        (dir, jobs)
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

    #[tokio::test(start_paused = true)]
    async fn transfer_observer_refreshes_while_a_download_is_stalled() {
        struct Observer {
            completed: Vec<usize>,
            deadline: Option<tokio::time::Instant>,
            release: Option<tokio::sync::oneshot::Sender<()>>,
        }
        impl TransferObserver<Result<usize, ()>> for Observer {
            fn completed(&mut self, index: usize, _: &Result<usize, ()>) {
                self.completed.push(index);
                if index == 1 {
                    self.deadline =
                        Some(tokio::time::Instant::now() + std::time::Duration::from_millis(100));
                }
            }
            fn flush(&mut self) {
                if self.deadline.take().is_some() {
                    assert_eq!(self.completed, [1]);
                    self.release.take().unwrap().send(()).unwrap();
                }
            }
            async fn refresh(&mut self) {
                let Some(deadline) = self.deadline else {
                    return std::future::pending().await;
                };
                tokio::time::sleep_until(deadline).await;
                self.flush();
            }
        }
        let executor = executor(2, 1);
        let (_dir, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["a", "b"]);
        let jobs: Vec<_> = handles
            .into_iter()
            .enumerate()
            .map(|(index, handle)| RemoteJob::new(handle, index))
            .collect();
        let (release, released) = tokio::sync::oneshot::channel();
        let released = Mutex::new(Some(released));
        let mut observer = Observer {
            completed: Vec::new(),
            deadline: None,
            release: Some(release),
        };
        let results = executor
            .run_collected(
                &jobs,
                |_, index| {
                    let gate = (*index == 0).then(|| released.lock().unwrap().take().unwrap());
                    let index = *index;
                    async move {
                        if let Some(gate) = gate {
                            gate.await.unwrap();
                        }
                        Ok(index)
                    }
                },
                || unreachable!("not cancelled"),
                &mut observer,
            )
            .await;
        assert_eq!(results, [Ok(0), Ok(1)]);
        assert_eq!(observer.completed, [1, 0]);
    }

    #[tokio::test(start_paused = true)]
    async fn progress_flushes_while_another_coordinator_owns_transfer_capacity() {
        use gat_core::progress::{ActivityBackend, ProgressActivity, ProgressTask};
        struct Counter(std::sync::atomic::AtomicU64);
        impl ActivityBackend for Counter {
            fn inc(&self, delta: u64) {
                self.0.fetch_add(delta, Ordering::Relaxed);
            }
            fn set_activity(&self, _: &ProgressActivity) {}
            fn finish(&self) {}
        }
        let executor = executor(2, 1);
        let (_dir, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["a", "b"]);
        let jobs: Vec<_> = handles
            .into_iter()
            .enumerate()
            .map(|(index, handle)| RemoteJob::new(handle, index))
            .collect();
        let counter = Arc::new(Counter(std::sync::atomic::AtomicU64::new(0)));
        let task = ProgressTask::from_backend(counter.clone());
        let mut updates = crate::ProgressUpdates::new(task.handle());
        for completed in [0, 2] {
            let held = executor.try_transfer(jobs[0].handle.id(), 1).unwrap();
            let mut observer =
                updates.observe(|_, result: &Result<usize, ()>| u64::from(result.is_ok()));
            let transfers = executor.run_collected(
                &jobs,
                |_, index| {
                    let index = *index;
                    async move { Ok(index) }
                },
                || unreachable!("not cancelled"),
                &mut observer,
            );
            tokio::pin!(transfers);
            assert!(futures::poll!(&mut transfers).is_pending());
            assert_eq!(counter.0.load(Ordering::Relaxed), completed);
            tokio::time::advance(crate::progress_reporting::REFRESH_INTERVAL).await;
            assert!(futures::poll!(&mut transfers).is_pending());
            assert_eq!(
                counter.0.load(Ordering::Relaxed),
                completed + 1,
                "completed work must be visible while the remaining job waits for capacity"
            );
            drop(held);
            assert_eq!(transfers.await, [Ok(0), Ok(1)]);
            assert_eq!(counter.0.load(Ordering::Relaxed), completed + 2);
        }
    }

    #[test]
    fn cancellation_wakes_capacity_waiters_without_starting_queued_jobs() {
        with_runtime(|| {
            let executor = executor(1, 1);
            let (_dir, jobs) = remotes(&["a"]);
            let held = executor.try_transfer(jobs[0].handle.id(), 1).unwrap();
            tokio::runtime::Handle::current().block_on(async {
                let cancelled = || Err::<(), _>("cancelled");
                let mut observer = ();
                let transfers = executor.run_collected(
                    &jobs,
                    |_, _| async { panic!("queued work must not start") },
                    cancelled,
                    &mut observer,
                );
                tokio::pin!(transfers);
                assert!(futures::poll!(&mut transfers).is_pending());
                executor.cancellation().cancel();
                assert_eq!(transfers.await, vec![Err("cancelled")]);
            });
            drop(held);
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

    #[test]
    fn cancellation_drains_active_jobs_and_marks_pending_results_in_order() {
        with_runtime(|| {
            let executor = executor(1, 1);
            let (_dir, jobs) = remotes(&["a", "b"]);
            tokio::runtime::Handle::current().block_on(async {
                let (release, released) = tokio::sync::oneshot::channel();
                let released = Mutex::new(Some(released));
                let cancelled = || Err("cancelled");
                let mut observer = ();
                let transfers = executor.run_collected(
                    &jobs,
                    |_, index| {
                        assert_eq!(*index, 0, "no admission after cancellation");
                        let released = released.lock().unwrap().take().unwrap();
                        async {
                            executor.cancellation().cancel();
                            released.await.unwrap();
                            Ok(0)
                        }
                    },
                    cancelled,
                    &mut observer,
                );
                tokio::pin!(transfers);
                assert!(futures::poll!(&mut transfers).is_pending());
                assert!(executor.is_cancelled());
                assert!(executor.try_transfer(jobs[0].handle.id(), 1).is_none());
                release.send(()).unwrap();
                assert_eq!(transfers.await, vec![Ok(0), Err("cancelled")]);
                assert!(executor.try_transfer(jobs[0].handle.id(), 1).is_some());
            });
        });
    }

    #[test]
    fn transfer_queue_drops_queues_whose_head_reaches_the_frontier() {
        with_runtime(|| {
            let executor = executor(8, 8);
            let (_dir, jobs) = remotes(&["a", "b"]);
            let [a, b] = [jobs[0].handle.id(), jobs[1].handle.id()];
            let mut queue = TransferQueue::default();
            queue.push(a, 0, ());
            queue.push(b, 1, ());
            queue.push(a, 2, ());
            queue.push(b, 3, ());
            let mut started = Vec::new();
            queue.admit(
                &executor,
                2,
                |_, ()| 1,
                |index, (), lease| {
                    started.push((index, lease));
                },
            );
            let mut started: Vec<_> = started.into_iter().map(|(index, _)| index).collect();
            started.sort_unstable();
            assert_eq!(started, [0, 1], "only jobs below the frontier start");
            assert!(queue.is_empty(), "queues past the frontier are dropped");
        });
    }

    #[test]
    fn best_effort_cancellation_finishes_active_jobs_and_cancels_queued_ones() {
        with_runtime(|| {
            // Two transfer places: jobs 0 and 1 start, job 2 stays queued.
            let executor = executor(2, 1);
            let (_dir, jobs) = remotes(&["a", "b", "c"]);
            let finished = Mutex::new(Vec::new());
            let mut results = vec![None; 3];
            executor.run_best_effort(
                &jobs,
                |_, index| {
                    assert!(*index < 2, "a queued job never starts after cancellation");
                    let index = *index;
                    let executor = &executor;
                    let finished = &finished;
                    async move {
                        if index == 0 {
                            executor.cancellation().cancel();
                        }
                        // Both active jobs observe cancellation and still finish.
                        tokio::task::yield_now().await;
                        finished.lock().unwrap().push(index);
                        Ok::<_, &str>(index)
                    }
                },
                || "cancelled",
                &mut (),
                |index, result| results[index] = Some(result),
            );
            assert_eq!(results, [Some(Ok(0)), Some(Ok(1)), Some(Err("cancelled"))]);
            let mut finished = finished.into_inner().unwrap();
            finished.sort_unstable();
            assert_eq!(finished, [0, 1]);
        });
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
            let (_dir, jobs) = remotes(&["remote"]);
            let id = jobs[0].handle.id();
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

    /// Every job body observes the handle its job was built with, so the
    /// scheduling identity and the operator a body uses cannot diverge.
    #[test]
    fn run_all_job_body_always_observes_its_own_jobs_handle_identity() {
        with_runtime(|| {
            let executor = executor(4, 4);
            let (_dir, jobs) = remotes(&["a", "b", "a", "b"]);
            let expected_ids: Vec<RemoteId> = jobs.iter().map(|j| j.handle.id()).collect();
            let results = executor.run_all(&jobs, |handle, i| {
                let observed = handle.id();
                let i = *i;
                async move { (i, observed) }
            });
            for (i, observed) in results {
                assert_eq!(
                    observed, expected_ids[i],
                    "job {i}'s body observed a different RemoteHandle identity than the \
                     handle it was constructed with"
                );
            }
        });
    }

    #[test]
    fn run_ordered_returns_results_in_original_index_order() {
        with_runtime(|| {
            let executor = executor(4, 4);
            let (_dir, remote_of) = remotes(&["a", "b", "a", "b", "a"]);
            let results = executor.run_all(&remote_of, |_handle, i| {
                let i = *i;
                async move { i * 10 }
            });
            assert_eq!(results, vec![0, 10, 20, 30, 40]);
        });
    }

    /// Deliberately make later-indexed jobs finish
    /// *before* earlier-indexed ones using explicit completion gates and assert the returned result order
    /// still follows semantic input order, not completion order.
    #[test]
    fn run_ordered_preserves_input_order_under_reversed_completion_order() {
        with_runtime(|| {
            let executor = executor(8, 8);
            let (_dir, remote_of) = remotes(&["a", "b", "c", "d", "e"]);
            let total = remote_of.len();
            let (completed, _) = tokio::sync::watch::channel(total);
            let results = executor.run_all(&remote_of, move |_handle, i| {
                let i = *i;
                let completed = completed.clone();
                let mut turn = completed.subscribe();
                async move {
                    turn.wait_for(|next| *next == i + 1).await.unwrap();
                    completed.send_replace(i);
                    i
                }
            });
            assert_eq!(
                results,
                vec![0, 1, 2, 3, 4],
                "result order must follow input index order, not completion order"
            );
        });
    }

    /// Same reversed-completion property as above, but for a run whose
    /// first job is also the one that fails: the first surfaced error
    /// must be the first *input-order* error even though it's the last
    /// job to actually complete.
    #[test]
    fn run_ordered_first_error_follows_input_order_under_reversed_completion() {
        with_runtime(|| {
            let executor = executor(8, 8);
            let (_dir, remote_of) = remotes(&["a", "b", "c"]);
            let (completed, _) = tokio::sync::watch::channel(3);
            let results: Vec<Result<usize, String>> = executor.run_all(&remote_of, |_handle, i| {
                let i = *i;
                let completed = completed.clone();
                let mut turn = completed.subscribe();
                async move {
                    turn.wait_for(|next| *next == i + 1).await.unwrap();
                    completed.send_replace(i);
                    if i == 0 {
                        Err(format!("job {i} failed"))
                    } else {
                        Ok(i)
                    }
                }
            });
            let first_err = results.iter().find_map(|r| r.as_ref().err());
            assert_eq!(
                first_err,
                Some(&"job 0 failed".to_string()),
                "first surfaced error must be the first input-order error, not completion order"
            );
        });
    }

    #[test]
    fn run_ordered_never_exceeds_global_concurrency() {
        with_runtime(|| {
            let executor = executor(3, 100);
            let (_dir, remote_of) = remotes(&["a", "b", "c", "d", "e", "f", "g", "h"]);
            let current = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let _ = executor.run_all(&remote_of, |_handle, _| {
                let current = Arc::clone(&current);
                let peak = Arc::clone(&peak);
                async move {
                    let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    current.fetch_sub(1, Ordering::SeqCst);
                }
            });
            assert!(
                peak.load(Ordering::SeqCst) <= 3,
                "observed concurrency {} exceeded the configured global limit",
                peak.load(Ordering::SeqCst)
            );
        });
    }

    #[test]
    fn run_ordered_never_exceeds_per_remote_concurrency() {
        with_runtime(|| {
            let executor = executor(8, 2);
            // Eight jobs all targeting the same remote: per-remote limit (2)
            // must still cap concurrency even though the global limit (8)
            // would otherwise allow all eight to run at once.
            let (_dir, remote_of) = remotes(&["only"; 8]);
            let current = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let _ = executor.run_all(&remote_of, |_handle, _| {
                let current = Arc::clone(&current);
                let peak = Arc::clone(&peak);
                async move {
                    let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    current.fetch_sub(1, Ordering::SeqCst);
                }
            });
            assert!(
                peak.load(Ordering::SeqCst) <= 2,
                "observed per-remote concurrency {} exceeded the configured limit",
                peak.load(Ordering::SeqCst)
            );
        });
    }

    /// A slow remote and a fast remote must progress concurrently within
    /// the configured budgets. A remote with many slow jobs must not prevent a
    /// different remote's jobs from completing promptly.
    #[test]
    fn slow_remote_does_not_starve_a_fast_remote() {
        with_runtime(|| {
            let executor = executor(2, 1);
            let names = ["slow", "slow", "slow", "slow", "slow", "slow", "fast"];
            let (_dir, handles) = crate::remote_session::test_support::open_handles(&names);
            let jobs: Vec<RemoteJob<&str>> = handles
                .into_iter()
                .zip(names)
                .map(|(handle, name)| RemoteJob::new(handle, name))
                .collect();
            let completion_order: Arc<Mutex<Vec<&str>>> = Arc::default();
            let (finished, fast_finished) = tokio::sync::watch::channel(false);
            tokio::runtime::Handle::current().block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(5),
                    executor.run_all_async(&jobs, |_: &RemoteHandle, remote| {
                        let completion_order = Arc::clone(&completion_order);
                        let mut fast_finished = fast_finished.clone();
                        let finished = finished.clone();
                        let remote = *remote;
                        async move {
                            if remote == "slow" {
                                fast_finished.wait_for(|done| *done).await.unwrap();
                            }
                            completion_order.lock().unwrap().push(remote);
                            if remote == "fast" {
                                finished.send_replace(true);
                            }
                        }
                    }),
                )
                .await
                .expect("scheduler must admit the fast remote while slow work is blocked");
            });
            let order = completion_order.lock().unwrap();
            let fast_pos = order.iter().position(|r| *r == "fast").unwrap();
            assert!(
                fast_pos < order.len() - 1,
                "the fast remote's single job must not be stuck behind every slow-remote job: \
                 completion order was {order:?}"
            );
        });
    }

    #[test]
    fn run_all_with_no_jobs_returns_empty() {
        with_runtime(|| {
            let executor = executor(4, 4);
            let results: Vec<i32> =
                executor.run_all(&[] as &[RemoteJob<usize>], |_handle, _| async { 0 });
            assert!(results.is_empty());
        });
    }

    /// Blocking byte-copy bodies dispatched through owned `spawn_blocking`
    /// tasks (as real transfer bodies are) overlap within one run instead
    /// of stalling it on the coordinator's Tokio thread.
    #[test]
    fn run_all_overlaps_blocking_byte_copy_bodies() {
        with_runtime(|| {
            let executor = executor(8, 8);
            let (_dir, remote_of) = remotes(&["a", "b", "c", "d"]);
            let current = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let _: Vec<()> = executor.run_all(&remote_of, |_handle, _| {
                let current = Arc::clone(&current);
                let peak = Arc::clone(&peak);
                async move {
                    tokio::task::spawn_blocking(move || {
                        let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        // sleep-ok: genuinely blocking (not async) sleep,
                        // simulating a synchronous byte-copy body so
                        // several overlap on the blocking thread pool.
                        std::thread::sleep(Duration::from_millis(20));
                        current.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
                    .unwrap();
                }
            });
            assert!(
                peak.load(Ordering::SeqCst) > 1,
                "blocking byte-copy bodies in the same run must overlap on the \
                 blocking thread pool, not serialize one job at a time; observed peak \
                 concurrent blocking work was {}",
                peak.load(Ordering::SeqCst)
            );
        });
    }

    /// A run much larger than the configured remote concurrency
    /// still dispatches every job, in input order, without exceeding the
    /// configured limit.
    #[test]
    fn a_run_larger_than_remote_concurrency_dispatches_every_job_within_the_limit() {
        with_runtime(|| {
            let executor = executor(3, 3);
            let names: Vec<&str> = (0..64).map(|_| "only").collect();
            let (_dir, remote_of) = remotes(&names);
            let current = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let results = executor.run_all(&remote_of, |_handle, i| {
                let i = *i;
                let current = Arc::clone(&current);
                let peak = Arc::clone(&peak);
                async move {
                    let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    current.fetch_sub(1, Ordering::SeqCst);
                    i
                }
            });
            assert_eq!(
                results,
                (0..64).collect::<Vec<_>>(),
                "every job in a run far larger than the concurrency limit must still \
                 be dispatched and returned in input order"
            );
            assert!(
                peak.load(Ordering::SeqCst) <= 3,
                "observed concurrency {} exceeded the configured limit even for a run \
                 much larger than that limit",
                peak.load(Ordering::SeqCst)
            );
        });
    }

    /// The global budget belongs to the executor, not to one run: two
    /// concurrent runs sharing an executor never together exceed it.
    #[test]
    fn run_all_shares_global_budget_across_two_concurrent_calls() {
        let executor = Arc::new(executor(2, 100));
        let concurrent = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));

        let spawn_call = |input: (tempfile::TempDir, Vec<RemoteJob<usize>>)| {
            let executor = Arc::clone(&executor);
            let concurrent = Arc::clone(&concurrent);
            let max_seen = Arc::clone(&max_seen);
            std::thread::spawn(move || {
                let (_dir, names) = input;
                let rt = tokio::runtime::Runtime::new().unwrap();
                let _guard = rt.enter();
                let _: Vec<()> = executor.run_all(&names, |_handle, _| {
                    let concurrent = Arc::clone(&concurrent);
                    let max_seen = Arc::clone(&max_seen);
                    async move {
                        let now = concurrent.fetch_add(1, Ordering::SeqCst) + 1;
                        max_seen.fetch_max(now, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        concurrent.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            })
        };

        let t1 = spawn_call(remotes(&["a", "b", "c", "d"]));
        let t2 = spawn_call(remotes(&["e", "f", "g", "h"]));
        t1.join().unwrap();
        t2.join().unwrap();

        assert!(
            max_seen.load(Ordering::SeqCst) <= 2,
            "global budget of 2 must bound both concurrent executor calls combined, saw {}",
            max_seen.load(Ordering::SeqCst)
        );
    }

    /// Drives one `RemoteExecutor` through
    /// many sequential bounded runs -- standing in for the many runs a
    /// single long-running operation can dispatch one after another --
    /// and proves, across the *whole* sequence rather than
    /// just one call:
    ///
    /// - remote concurrency never exceeds the session's configured global
    ///   limit in any run, including while admitted jobs overlap;
    /// - each run's result order still follows semantic input order
    ///   despite later-indexed jobs finishing before earlier ones;
    /// - each `run_all` call's returned `Vec` is exactly that run's
    ///   own job count -- nothing accumulates across runs, i.e. there
    ///   is no operation-sized completion/reorder collection sitting
    ///   underneath the already-bounded per-run calls.
    #[test]
    fn many_sequential_runs_stay_bounded_ordered_and_within_limits() {
        with_runtime(|| {
            let executor = executor(3, 100);
            let current = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));

            // Sequential runs in one session reuse the same remote identities.
            let (_dir, remote_of) = remotes(&["a", "b", "c", "d", "e", "f", "g", "h"]);
            for run_index in 0..20 {
                let total = remote_of.len();
                let current = Arc::clone(&current);
                let peak = Arc::clone(&peak);
                let results = executor.run_all(&remote_of, move |_handle, i| {
                    let i = *i;
                    let current = Arc::clone(&current);
                    let peak = Arc::clone(&peak);
                    async move {
                        let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        // Allow admitted jobs to overlap without a wall-clock delay.
                        tokio::task::yield_now().await;
                        current.fetch_sub(1, Ordering::SeqCst);
                        i
                    }
                });
                assert_eq!(
                    results,
                    (0..total).collect::<Vec<_>>(),
                    "run {run_index}'s result order must follow input order, \
                     not completion order"
                );
                assert_eq!(
                    results.len(),
                    total,
                    "run {run_index}'s returned results must be exactly that \
                     run's own job count, not accumulated across earlier runs"
                );
            }

            assert!(
                peak.load(Ordering::SeqCst) <= 3,
                "observed concurrency {} exceeded the configured global limit across \
                 the whole multi-run sequence",
                peak.load(Ordering::SeqCst)
            );
        });
    }

    /// Queued runs and single admissions on one executor share one transfer
    /// admission: their combined concurrency never exceeds the global limit.
    #[test]
    fn run_all_and_run_transfer_one_share_one_transfer_admission() {
        let executor = Arc::new(executor(3, 100));
        let (_dir, run_jobs) = remotes(&["a", "b", "c", "d", "e"]);
        let (_dir2, one_jobs) = remotes(&["f", "g", "h"]);
        let current = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let body = |current: Arc<AtomicUsize>, peak: Arc<AtomicUsize>| async move {
            let now = current.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            tokio::task::yield_now().await;
            current.fetch_sub(1, Ordering::SeqCst);
        };

        let run_thread = {
            let executor = Arc::clone(&executor);
            let current = Arc::clone(&current);
            let peak = Arc::clone(&peak);
            std::thread::spawn(move || {
                let rt = tokio::runtime::Runtime::new().unwrap();
                let _guard = rt.enter();
                let _: Vec<()> = executor.run_all(&run_jobs, |_handle, _| {
                    body(Arc::clone(&current), Arc::clone(&peak))
                });
            })
        };

        let one_threads: Vec<_> = one_jobs
            .into_iter()
            .map(|job| {
                let executor = Arc::clone(&executor);
                let current = Arc::clone(&current);
                let peak = Arc::clone(&peak);
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    rt.block_on(executor.run_transfer_one(&job, |_handle, _| body(current, peak)));
                })
            })
            .collect();

        run_thread.join().unwrap();
        for handle in one_threads {
            handle.join().unwrap();
        }

        assert!(
            peak.load(Ordering::SeqCst) <= 3,
            "combined observed concurrency {} across run_all and run_transfer_one exceeded \
             the shared global limit -- run_transfer_one must draw from the same transfer \
             admission as run_all, not an independent budget",
            peak.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn run_transfer_one_does_not_construct_the_job_future_before_acquiring_permits() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_dir, mut jobs) = remotes(&["only", "only"]);
        let second = jobs.pop().unwrap();
        let first = jobs.pop().unwrap();
        rt.block_on(async {
            let executor = Arc::new(executor(1, 1));
            let first_started = Arc::new(tokio::sync::Notify::new());
            let release_first = Arc::new(tokio::sync::Notify::new());

            let first_task = {
                let executor = Arc::clone(&executor);
                let first_started = Arc::clone(&first_started);
                let release_first = Arc::clone(&release_first);
                tokio::spawn(async move {
                    executor
                        .run_transfer_one(&first, move |_handle, _| async move {
                            first_started.notify_one();
                            release_first.notified().await;
                        })
                        .await;
                })
            };
            first_started.notified().await;

            let constructed = Arc::new(AtomicUsize::new(0));
            let second_future = {
                let constructed = Arc::clone(&constructed);
                executor.run_transfer_one(&second, move |_handle, _| {
                    constructed.fetch_add(1, Ordering::SeqCst);
                    async {}
                })
            };
            tokio::pin!(second_future);

            assert!(futures::poll!(&mut second_future).is_pending());
            assert_eq!(
                constructed.load(Ordering::SeqCst),
                0,
                "the job closure must not run before its concurrency permits are acquired"
            );

            release_first.notify_one();
            first_task.await.unwrap();
            second_future.await;
            assert_eq!(constructed.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn cancelling_run_transfer_one_releases_its_lease() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_dir, mut jobs) = remotes(&["only", "only"]);
        let replacement = jobs.pop().unwrap();
        let cancelled = jobs.pop().unwrap();
        rt.block_on(async {
            let executor = Arc::new(executor(1, 1));
            let started = Arc::new(tokio::sync::Notify::new());

            let task = {
                let executor = Arc::clone(&executor);
                let started = Arc::clone(&started);
                tokio::spawn(async move {
                    executor
                        .run_transfer_one(&cancelled, move |_handle, _| async move {
                            started.notify_one();
                            std::future::pending::<()>().await;
                        })
                        .await;
                })
            };
            started.notified().await;
            task.abort();
            let _ = task.await;

            tokio::time::timeout(
                Duration::from_secs(1),
                executor.run_transfer_one(&replacement, |_handle, _| async {}),
            )
            .await
            .expect("a cancelled job must release its transfer lease");
        });
    }

    /// Several concurrent bare `run_transfer_one` calls (each on its own OS
    /// thread/runtime) against the same remote must still be capped by
    /// that remote's per-remote budget, exactly like `run_all` jobs
    /// targeting the same remote are.
    #[test]
    fn concurrent_run_transfer_one_calls_never_exceed_per_remote_concurrency() {
        let executor = Arc::new(executor(8, 2));
        let (_dir, jobs) = remotes(&["only"; 8]);
        let current = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let threads: Vec<_> = jobs
            .into_iter()
            .map(|job| {
                let executor = Arc::clone(&executor);
                let current = Arc::clone(&current);
                let peak = Arc::clone(&peak);
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    rt.block_on(executor.run_transfer_one(&job, |_handle, _| async move {
                        let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        current.fetch_sub(1, Ordering::SeqCst);
                    }));
                })
            })
            .collect();

        for handle in threads {
            handle.join().unwrap();
        }

        assert!(
            peak.load(Ordering::SeqCst) <= 2,
            "observed per-remote concurrency {} across concurrent run_transfer_one calls \
             exceeded the configured limit",
            peak.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn presence_and_transfer_use_independent_budgets() {
        with_runtime(|| {
            let one = RemoteConcurrency {
                global: nz(1),
                per_remote: nz(1),
            };
            let executor = RemoteExecutor::new(RemoteLimits {
                presence: one,
                transfer: one,
                physical_requests: nz(1),
            });
            let (_dir, mut jobs) = remotes(&["only", "only"]);
            let transfer = jobs.pop().unwrap();
            let presence = jobs.pop().unwrap();
            let barrier = Arc::new(tokio::sync::Barrier::new(3));

            tokio::runtime::Handle::current().block_on(async {
                let presence_barrier = Arc::clone(&barrier);
                let presence = executor.run_presence_one(&presence, move |_handle, _| async move {
                    presence_barrier.wait().await;
                });
                let transfer_barrier = Arc::clone(&barrier);
                let transfer = executor.run_transfer_one(&transfer, move |_handle, _| async move {
                    transfer_barrier.wait().await;
                });
                let both_started = barrier.wait();

                tokio::time::timeout(Duration::from_secs(1), async {
                    tokio::join!(presence, transfer, both_started)
                })
                .await
                .expect("presence and transfer must overlap under independent budgets");
            });
        });
    }

    #[test]
    fn unequal_presence_and_transfer_limits_are_enforced_independently() {
        with_runtime(|| {
            let executor = executor_with_limits(2, 2, 1, 1);
            let (_dir, jobs) = remotes(&["only"; 4]);
            let presence_current = Arc::new(AtomicUsize::new(0));
            let presence_peak = Arc::new(AtomicUsize::new(0));
            let transfer_current = Arc::new(AtomicUsize::new(0));
            let transfer_peak = Arc::new(AtomicUsize::new(0));

            tokio::runtime::Handle::current().block_on(async {
                let presence = jobs[..2].iter().map(|job| {
                    let current = Arc::clone(&presence_current);
                    let peak = Arc::clone(&presence_peak);
                    executor.run_presence_one(job, move |_handle, _| async move {
                        let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        current.fetch_sub(1, Ordering::SeqCst);
                    })
                });
                let transfer = jobs[2..].iter().map(|job| {
                    let current = Arc::clone(&transfer_current);
                    let peak = Arc::clone(&transfer_peak);
                    executor.run_transfer_one(job, move |_handle, _| async move {
                        let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        current.fetch_sub(1, Ordering::SeqCst);
                    })
                });
                futures::future::join(
                    futures::future::join_all(presence),
                    futures::future::join_all(transfer),
                )
                .await;
            });

            assert_eq!(presence_peak.load(Ordering::SeqCst), 2);
            assert_eq!(transfer_peak.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn cancelling_presence_work_releases_presence_permits() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_dir, mut jobs) = remotes(&["only", "only"]);
        let replacement = jobs.pop().unwrap();
        let cancelled = jobs.pop().unwrap();
        rt.block_on(async {
            let executor = Arc::new(executor_with_limits(1, 1, 4, 4));
            let started = Arc::new(tokio::sync::Notify::new());
            let task = {
                let executor = Arc::clone(&executor);
                let started = Arc::clone(&started);
                tokio::spawn(async move {
                    executor
                        .run_presence_one(&cancelled, move |_handle, _| async move {
                            started.notify_one();
                            std::future::pending::<()>().await;
                        })
                        .await;
                })
            };
            started.notified().await;
            task.abort();
            let _ = task.await;

            tokio::time::timeout(
                Duration::from_secs(1),
                executor.run_presence_one(&replacement, |_handle, _| async {}),
            )
            .await
            .expect("cancelled presence work must release both presence permits");
        });
    }
}
