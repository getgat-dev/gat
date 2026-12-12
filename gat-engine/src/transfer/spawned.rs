//! Remote work spawned onto the runtime, with completions collected by the
//! coordinator that started it.
//!
//! On a multi-thread runtime, as the binary builds (see
//! `src/process_resources.rs`), spawned work progresses on the runtime's
//! workers whether or not its coordinator is currently waiting, so a slow
//! selection walk never leaves started requests or upload bodies unpolled
//! while they hold admission leases. On a current-thread runtime it advances
//! only while the coordinator blocks. The coordinator only collects
//! completions: without waiting while it can still admit, and blocking only
//! when it must.
//!
//! A panic in spawned work is a bug wherever it originates, including inside
//! a backend library (`opendal`, `hyper`, `SQLite`), and is never reported as that
//! object's failure: the coordinator resumes it when it collects the task, so
//! the operation unwinds and the process ends with the panic message, printed
//! once by the thread that panicked, and Rust's panic exit code (101).
//!
//! Coordinators drain their spawned work before they finish. Dropping a
//! [`Spawned`] early, which happens only while a panic unwinds, aborts its
//! tasks, with these limits: a task releases its admission leases only when
//! the runtime next polls it; blocking work already handed to the blocking
//! pool (receiving into the cache, writing an upload body) runs to
//! completion regardless, so a received object can land in the cache without
//! a proof and an upload aborted mid-write never reaches its cleanup; and
//! completions not yet collected are lost.

use futures::{Stream, StreamExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

enum Event<C> {
    Completion(C),
    /// A task ended and dropped everything it held, including its leases.
    Finished,
}

pub(super) struct Spawned<C> {
    sender: mpsc::UnboundedSender<Event<C>>,
    receiver: mpsc::UnboundedReceiver<Event<C>>,
    /// Owns the tasks: dropping them aborts unfinished work, within the
    /// limits the module documentation describes.
    tasks: JoinSet<()>,
    running: usize,
}

impl<C: Send + 'static> Default for Spawned<C> {
    fn default() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self {
            sender,
            receiver,
            tasks: JoinSet::new(),
            running: 0,
        }
    }
}

impl<C: Send + 'static> Spawned<C> {
    /// Spawns `work`; its output becomes one completion.
    pub(super) fn spawn(&mut self, work: impl Future<Output = C> + Send + 'static) {
        self.spawn_stream(futures::stream::once(work));
    }

    /// Spawns `work`; each item becomes one completion. The task reports
    /// that it finished only after dropping the stream, so capacity its
    /// leases held is free again once [`Self::is_idle`] or a later
    /// completion is observed.
    pub(super) fn spawn_stream(&mut self, work: impl Stream<Item = C> + Send + 'static) {
        let sender = self.sender.clone();
        self.running += 1;
        self.tasks.spawn(async move {
            {
                let mut work = std::pin::pin!(work);
                while let Some(completion) = work.next().await {
                    // The receiver lives as long as the task set.
                    let _ = sender.send(Event::Completion(completion));
                }
            }
            let _ = sender.send(Event::Finished);
        });
    }

    /// Whether no spawned task is still running.
    pub(super) const fn is_idle(&self) -> bool {
        self.running == 0
    }

    /// A completion that is already available, without waiting.
    pub(super) fn try_next(&mut self) -> Option<C> {
        self.reap();
        loop {
            match self.receiver.try_recv() {
                Ok(Event::Completion(completion)) => return Some(completion),
                Ok(Event::Finished) => self.running -= 1,
                Err(_) => return None,
            }
        }
    }

    /// The next completion, or `None` once every task finished.
    pub(super) async fn next(&mut self) -> Option<C> {
        loop {
            if self.running == 0 {
                return self.try_next();
            }
            tokio::select! {
                event = self.receiver.recv() => match event.expect("the sender lives in self") {
                    Event::Completion(completion) => return Some(completion),
                    Event::Finished => self.running -= 1,
                },
                Some(joined) = self.tasks.join_next() => propagate_panic(joined),
            }
        }
    }

    /// Drops finished task handles and resumes a task's panic here, since a
    /// panicked task never reports that it finished.
    fn reap(&mut self) {
        while let Some(joined) = self.tasks.try_join_next() {
            propagate_panic(joined);
        }
    }
}

fn propagate_panic(joined: Result<(), tokio::task::JoinError>) {
    if let Err(error) = joined
        && error.is_panic()
    {
        std::panic::resume_unwind(error.into_panic());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completions_arrive_while_the_coordinator_is_not_waiting() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut spawned = Spawned::default();
        let (release, released) = std::sync::mpsc::channel::<()>();
        spawned.spawn(async move {
            release.send(()).unwrap();
            1
        });
        // The task ran on a worker without the coordinator polling it.
        released.recv().unwrap();
        let mut seen = None;
        while seen.is_none() {
            seen = spawned.try_next();
            std::thread::yield_now();
        }
        assert_eq!(seen, Some(1));
        assert_eq!(runtime.block_on(spawned.next()), None);
        assert!(spawned.is_idle());
    }

    #[test]
    fn a_stream_task_reports_every_item_then_finishes() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut spawned = Spawned::default();
        spawned.spawn_stream(futures::stream::iter([1, 2, 3]));
        let mut items = Vec::new();
        while let Some(item) = runtime.block_on(spawned.next()) {
            items.push(item);
        }
        assert_eq!(items, [1, 2, 3]);
        assert!(spawned.is_idle());
    }

    /// A coordinator blocked on a spawned task that has not completed still
    /// publishes its pending progress once the refresh interval passes.
    #[tokio::test(start_paused = true)]
    async fn waiting_on_pending_spawned_work_refreshes_progress() {
        use futures::FutureExt;
        use gat_core::progress::{ActivityBackend, ProgressActivity, ProgressTask};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        #[derive(Default)]
        struct Published(AtomicU64);
        impl ActivityBackend for Published {
            fn inc(&self, delta: u64) {
                self.0.fetch_add(delta, Ordering::SeqCst);
            }
            fn set_activity(&self, _activity: &ProgressActivity) {}
            fn finish(&self) {}
        }

        let published = Arc::new(Published::default());
        let task = ProgressTask::from_backend(published.clone());
        let mut progress = crate::ProgressUpdates::new(task.handle());
        let mut spawned = Spawned::default();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        spawned.spawn(async move {
            released.await.unwrap();
            7
        });
        progress.inc(3);
        {
            let mut next = std::pin::pin!(progress.wait(spawned.next()));
            assert!(next.as_mut().now_or_never().is_none());
            assert_eq!(published.0.load(Ordering::SeqCst), 0);
            tokio::time::advance(crate::progress_reporting::REFRESH_INTERVAL).await;
            assert!(
                next.as_mut().now_or_never().is_none(),
                "the work is pending"
            );
            assert_eq!(published.0.load(Ordering::SeqCst), 3);
            release.send(()).unwrap();
            assert_eq!(next.await, Some(7));
        }
        assert_eq!(spawned.next().await, None);
    }

    #[test]
    #[should_panic(expected = "spawned work panicked")]
    fn a_panicking_task_panics_the_coordinator() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut spawned = Spawned::<()>::default();
        spawned.spawn(async { panic!("spawned work panicked") });
        runtime.block_on(spawned.next());
    }
}
