//! The streaming download coordinator behind `fetch` and `pull`.
//!
//! Cached objects are verified in batches on workers, so hashing never keeps
//! the coordinator from collecting downloads and starting queued ones. An
//! object leaves its batch as soon as its status is known: a hit completes, a
//! miss queues for download. Two kinds wait for the end of their batch. Hits
//! that a recorded proof confirms are too fast to report one by one. For
//! current paths in a pull, misses first try matching working files together:
//! a search blocks the coordinator until its first result, so a slow file
//! searched alone would hold back the misses found after it.
//!
//! While only verification runs, the next batch waits for the one before it
//! and for a full span, to amortize the proof lookup. While downloads run or
//! wait, batches overlap and start once [`VERIFICATION_BATCH`] objects are
//! pending or the coordinator would otherwise block, so later misses join
//! soon. A drain, a failure or a full window of repeated paths starts a batch
//! at once: a walk with few distinct objects must not postpone all transfers
//! until the end.

use super::failure::{LowestFailure, Severity};
use super::in_flight::InFlight;
use super::receive::{ReceiveObject, Received, WorkerError, start_receives};
use super::spawned::Spawned;
use super::{
    MAX_ACTIVE_VERIFICATIONS, ReceiveError, Routing, TransferCacheOperation, TransferFiles,
    TransferServices, VERIFICATION_BATCH,
};
use crate::remote_executor::TransferQueue;
use gat_core::oid::Oid;
use gat_core::progress::{ProgressActivity, ProgressHandle};
use gat_io::{CachePublication, CacheWriter, FreshVerification, ObjectVerification, RemoteClient};

/// Cache publications by origin. Already cached objects contribute to neither count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DownloadOutcome {
    /// Objects recovered from current working files instead of downloaded.
    pub recovered: usize,
    pub downloaded: usize,
}

/// A stopped download pipeline, after every started task has drained.
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct DownloadFailure {
    /// Objects published by this pipeline, excluding cache hits.
    pub completed: DownloadOutcome,
    /// The failure selected according to [`Downloader`]'s error policy.
    #[source]
    pub source: ReceiveError,
}

/// Streams objects into one download pipeline through an operation's shared
/// cache, remote session and remote executor. Objects the cache already holds
/// are never downloaded, and no remote is opened for them.
///
/// At most [`crate::limits::TransferLimits::in_flight`] objects are
/// unfinished at once. Downloads run as spawned tasks that progress independently of
/// the caller's walk. [`Self::download`] consumes the downloader and hands it
/// back while the pipeline runs; on the first failure it instead drains
/// started downloads, publishes every object received so far, and returns the
/// [reported failure](#reported-failure), leaving nothing to finish.
/// Otherwise call [`Self::finish`] once the walk ends, even when the walk
/// itself failed.
///
/// # Reported failure
///
/// After a failure no object at or past the lowest failing input index is
/// started, while every object before it still completes. The returned
/// failure is the lowest-index local failure (see
/// [`ReceiveError::is_remote`]) if any object failed locally, and otherwise
/// the lowest-index remote failure. A caller that tolerates remote failures
/// therefore never loses a local one. Which failure is reported is
/// independent of completion order, except that a local failure past the
/// lowest failing index is seen only when work on it had already started.
///
/// # Dropping
///
/// A downloader dropped without finishing (a panic unwinding through the
/// caller) aborts its downloads and publishes the proofs it already
/// collected. Aborting does not undo blocking work already running: a
/// received object can still land in the cache without a proof.
pub struct Downloader<'op>(Box<Pipeline<'op>>);

// Keep the running pipeline in one place. Every admission hands the
// caller back ownership of only the handle, even for a repeated path.
struct Pipeline<'op> {
    services: TransferServices<'op>,
    cache_writer: CacheWriter,
    /// Working files to search for recoverable misses. A running search
    /// borrows them, so [`Self::recovers`] tells whether there are any.
    sources: Option<gat_io::RecoverySources<'op>>,
    recovers: bool,
    in_flight: InFlight<ReceiveObject>,
    /// Admitted indices awaiting cache verification, in input order.
    unverified: Vec<usize>,
    active_verifications: usize,
    /// Cache misses that may still be recovered from working files.
    recoverable: Vec<usize>,
    queue: TransferQueue<RemoteClient>,
    spawned: Spawned<Completion>,
    publications: Vec<CachePublication>,
    completed: DownloadOutcome,
    error: LowestFailure<ReceiveError>,
    progress: ProgressHandle,
    files: Option<&'op TransferFiles<'op>>,
    passes_absent_objects: bool,
}

/// What a pipeline's spawned work reports.
enum Completion {
    Received(Received),
    /// A running verification found this status for the object at this index.
    Status(usize, ObjectVerification),
    /// A verification batch ended, after every status it reported.
    Verified {
        indices: Vec<usize>,
        result: Result<FreshVerification, tokio::task::JoinError>,
    },
}

impl From<Received> for Completion {
    fn from(received: Received) -> Self {
        Self::Received(received)
    }
}

impl<'op> Downloader<'op> {
    pub(crate) fn new(services: TransferServices<'op>, progress: ProgressHandle) -> Self {
        Self(Box::new(Pipeline {
            cache_writer: services.cache_root.writer(),
            sources: None,
            recovers: false,
            queue: TransferQueue::new(services.remote_executor.clone()),
            services,
            in_flight: InFlight::default(),
            unverified: Vec::new(),
            active_verifications: 0,
            recoverable: Vec::new(),
            spawned: Spawned::default(),
            publications: Vec::new(),
            completed: DownloadOutcome::default(),
            error: LowestFailure::default(),
            progress,
            files: None,
            passes_absent_objects: false,
        }))
    }

    /// Track which objects have already contributed their paths to a
    /// shared counter.
    #[must_use]
    pub(crate) fn for_files(mut self, files: &'op TransferFiles<'op>) -> Self {
        self.0.files = Some(files);
        self
    }

    /// Continue past an object its remote does not hold, and report it only
    /// from [`Self::finish`]. Every other failure still stops the pipeline.
    #[must_use]
    pub fn past_absent_objects(mut self) -> Self {
        self.0.passes_absent_objects = true;
        self
    }

    /// A pull can recover an object from any selected current path.
    #[must_use]
    pub fn with_worktree_recovery(
        mut self,
        view: crate::DesiredView<'op>,
        selection: &'op gat_core::selection::Selection,
        policy: crate::ReconciliationPolicy,
    ) -> Self {
        let sources = view.checkout_sources(self.0.services.recovery_source(), selection, policy);
        self.0.search(sources);
        self
    }

    /// How objects resolve to remotes in this operation.
    #[must_use]
    pub const fn routing(&self) -> Routing<'op> {
        self.0.services.routing()
    }

    /// Credit another current path when its shared object is available.
    ///
    /// # Errors
    /// Like a new download, a full window can surface the earliest failure.
    pub fn share_path(mut self, oid: Oid) -> Result<Self, Box<DownloadFailure>> {
        let pipeline = &mut self.0;
        if pipeline.in_flight.share(
            pipeline.services.limits.transfer.in_flight,
            &pipeline.progress,
            oid,
        ) {
            pipeline.make_room(true)?;
        }
        Ok(self)
    }

    /// Admits `object`, which callers deduplicate by OID, and returns the
    /// downloader once fewer than the in-flight limit remain unfinished.
    ///
    /// # Errors
    /// Returns the [reported failure](Self#reported-failure), or
    /// cancellation, once started downloads drained and received objects
    /// were published.
    pub fn download(mut self, object: ReceiveObject) -> Result<Self, Box<DownloadFailure>> {
        self.0.admit(object)?;
        Ok(self)
    }

    /// Downloads every admitted object.
    ///
    /// # Errors
    /// Returns the [reported failure](Self#reported-failure), or
    /// cancellation; objects received before it are still published.
    pub fn finish(mut self) -> Result<DownloadOutcome, Box<DownloadFailure>> {
        self.0.finish()
    }
}

impl<'op> Pipeline<'op> {
    fn admit(&mut self, object: ReceiveObject) -> Result<(), Box<DownloadFailure>> {
        let entries = object.entries;
        let index = self.in_flight.admit_for(object, entries);
        if index == 0 {
            self.progress.set_activity(ProgressActivity::Working);
        }
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_admission(self.in_flight.len());
        self.unverified.push(index);
        let flush = self
            .in_flight
            .take_shared_window(self.services.limits.transfer.in_flight);
        self.make_room(flush)
    }

    fn make_room(&mut self, flush: bool) -> Result<(), Box<DownloadFailure>> {
        self.advance(self.services.limits.transfer.in_flight.get() - 1, flush);
        if self.stopping() {
            self.drain();
            return Err(Box::new(self.failure()));
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<DownloadOutcome, Box<DownloadFailure>> {
        self.drain();
        if self.stopping() || self.error.has_reported() {
            return Err(Box::new(self.failure()));
        }
        debug_assert_eq!(self.in_flight.len(), 0, "every admitted object completes");
        Ok(self.completed)
    }

    fn search(&mut self, sources: gat_io::RecoverySources<'op>) {
        self.sources = Some(sources);
        self.recovers = true;
    }

    /// Capture the count after draining, including concurrently completed work.
    fn failure(&mut self) -> DownloadFailure {
        DownloadFailure {
            completed: self.completed,
            source: self.error.take_or(|| ReceiveError::Cancelled),
        }
    }

    /// Finishes every started download and verification, then persists
    /// collected proofs.
    fn drain(&mut self) {
        self.advance(0, true);
        // A batch ends, with its proofs, only after its last object completed.
        while !self.spawned.is_idle() {
            self.wait();
        }
        self.publish();
        self.services
            .cache_session
            .finish_recovery(self.sources.take());
    }

    fn stopping(&self) -> bool {
        self.error.is_set() || self.services.remote_executor.is_cancelled()
    }

    /// Collects completions, verifies and starts ready work until at most
    /// `keep` objects remain unfinished, or after a failure or cancellation
    /// until all started work finished. Blocks on the runtime only while it
    /// must wait, so admission below the limit costs no runtime entry.
    fn advance(&mut self, keep: usize, flush: bool) {
        loop {
            self.collect_ready();
            self.recover();
            self.start_downloads();
            if self.verification_due(keep, flush) {
                self.verify();
                continue;
            }
            if self.spawned.is_idle() {
                // This downloader is its operation's only transfer
                // coordinator and admission never refuses work while nothing
                // is held, so with nothing running every queued download was
                // just started or cancelled.
                assert!(self.queue.is_empty(), "an idle downloader queues nothing");
                break;
            }
            if !self.stopping() && self.in_flight.len() <= keep {
                break;
            }
            self.wait();
        }
        if self.publications.len() >= gat_io::VERIFY_WINDOW {
            self.publish();
        }
    }

    /// Blocks until the next completion, if any task still runs.
    fn wait(&mut self) {
        let next = tokio::runtime::Handle::current().block_on(self.spawned.next());
        if let Some(completion) = next {
            self.process(completion);
        }
    }

    fn collect_ready(&mut self) {
        while let Some(completion) = self.spawned.try_next() {
            self.process(completion);
        }
    }

    fn process(&mut self, completion: Completion) {
        match completion {
            Completion::Received((index, result)) => self.received(index, result),
            Completion::Status(index, status) => match status {
                ObjectVerification::Valid => self.available(index),
                ObjectVerification::Missing if self.may_recover(index) => {}
                ObjectVerification::Missing | ObjectVerification::Corrupt => self.enqueue(index),
            },
            Completion::Verified { indices, result } => {
                self.active_verifications -= 1;
                match result {
                    Ok(completed) => self.commit_verification(&indices, completed),
                    // Only a worker that never started is lost: a started
                    // one runs to its end, and its panic resumes here.
                    Err(source) => {
                        let index = indices[0];
                        let path = self.in_flight.get(index).representative_path.clone();
                        self.record_error(index, ReceiveError::TaskFailed { path, source });
                    }
                }
            }
        }
    }

    /// Fails queued downloads as cancelled after cancellation, and otherwise
    /// starts every download admission allows.
    fn start_downloads(&mut self) {
        let objects = &self.in_flight;
        let cancelled = start_receives(
            &mut self.queue,
            self.services.remote_executor,
            &self.cache_writer,
            |index| objects.get(index).oid,
            &mut self.spawned,
        );
        for index in cancelled {
            self.record_error(index, ReceiveError::Cancelled);
        }
    }

    /// Whether pending objects should be verified now; see the module
    /// documentation. After a failure only objects before it still matter:
    /// one of them may fail earlier.
    fn verification_due(&mut self, keep: usize, flush: bool) -> bool {
        if self.services.remote_executor.is_cancelled()
            || self.active_verifications == MAX_ACTIVE_VERIFICATIONS
        {
            return false;
        }
        if let Some(frontier) = self.error.frontier() {
            self.unverified.retain(|index| *index < frontier);
        }
        if self.unverified.is_empty() {
            return false;
        }
        let blocks = self.in_flight.len() > keep;
        flush
            || self.error.is_set()
            || if self.is_downloading() {
                blocks || self.unverified.len() >= VERIFICATION_BATCH
            } else {
                blocks && self.active_verifications == 0
            }
    }

    /// Whether downloads run or wait, not only verification.
    fn is_downloading(&self) -> bool {
        !self.queue.is_empty() || self.spawned.running() > self.active_verifications
    }

    /// Starts verifying the pending objects, or while downloads run or wait,
    /// the next batch of them.
    fn verify(&mut self) {
        let limit = if self.is_downloading() {
            VERIFICATION_BATCH
        } else {
            usize::MAX
        };
        let batch = self.unverified.len().min(limit);
        let indices: Vec<_> = self.unverified.drain(..batch).collect();
        let oids = indices
            .iter()
            .map(|index| self.in_flight.get(*index).oid)
            .collect();
        let prepared = self
            .services
            .cache_session
            .prepare_fresh_verification(self.services.cache_root, oids);
        self.active_verifications += 1;
        let executor = self.services.remote_executor.clone();
        self.spawned.spawn_reporting(|reporter| async move {
            let cancellation = executor.cancellation();
            let slots = indices.clone();
            let result = executor
                .local(move || {
                    prepared.verify(
                        |slot, status| reporter.report(Completion::Status(slots[slot], status)),
                        || cancellation.is_cancelled(),
                    )
                })
                .await;
            Completion::Verified { indices, result }
        });
    }

    /// Persists a finished batch's proofs, then records its failure and the
    /// objects it left for its end, unless cancellation cut the batch short.
    fn commit_verification(&mut self, indices: &[usize], completed: FreshVerification) {
        let (statuses, result) = self
            .services
            .cache_session
            .commit_fresh_verification(self.services.cache_root, completed);
        if self.services.remote_executor.is_cancelled() {
            return;
        }
        if let Err(source) = result {
            let index = indices[statuses.len()];
            let path = &self.in_flight.get(index).representative_path;
            let error = ReceiveError::cache(TransferCacheOperation::Verify, path, source);
            self.record_error(index, error);
        }
        for (&index, status) in indices.iter().zip(statuses) {
            match status {
                ObjectVerification::Valid if self.in_flight.contains(index) => {
                    self.available(index);
                }
                ObjectVerification::Missing if self.may_recover(index) => {
                    self.recoverable.push(index);
                }
                _ => {}
            }
        }
    }

    /// Whether a working file may still supply the object at `index`.
    fn may_recover(&self, index: usize) -> bool {
        self.recovers && self.in_flight.contains(index) && self.in_flight.get(index).allow_recovery
    }

    /// Searches working files for recoverable misses. Downloads continue
    /// between searches, and a miss without a source joins them at once.
    fn recover(&mut self) {
        // Downloads and verifications collected between searches can add
        // further misses.
        while !self.recoverable.is_empty() && !self.services.remote_executor.is_cancelled() {
            let mut pending = std::mem::take(&mut self.recoverable);
            // Concurrent batches can finish out of order.
            pending.sort_unstable();
            for batch in pending.chunks(VERIFICATION_BATCH) {
                self.recover_batch(batch);
            }
        }
    }

    fn recover_batch(&mut self, batch: &[usize]) {
        if self.services.remote_executor.is_cancelled() || self.error.excludes(batch[0]) {
            return;
        }
        let requests: Vec<_> = batch
            .iter()
            .take_while(|index| !self.error.excludes(**index))
            .enumerate()
            .map(|(slot, &index)| {
                let object = self.in_flight.get(index);
                (slot, object.oid, object.representative_path.clone())
            })
            .collect();
        let mut sources = self
            .sources
            .take()
            .expect("recovery requires a selected worktree");
        sources.recover_selected(&self.cache_writer.clone(), requests, |slot, result| {
            self.collect_ready();
            self.recovered(batch[slot], result);
            self.start_downloads();
            self.error
                .frontier()
                .map(|limit| batch.partition_point(|index| *index < limit))
        });
        self.sources = Some(sources);
    }

    fn recovered(&mut self, index: usize, result: gat_io::CacheResult<Option<CachePublication>>) {
        match result {
            Ok(Some(receipt)) => {
                self.publications.push(receipt);
                self.completed.recovered += 1;
                self.available(index);
            }
            Ok(None) => self.enqueue(index),
            Err(source) => {
                let path = &self.in_flight.get(index).representative_path;
                let error = ReceiveError::cache(TransferCacheOperation::Recover, path, source);
                self.record_error(index, error);
            }
        }
    }

    fn enqueue(&mut self, index: usize) {
        if self.services.remote_executor.is_cancelled() || self.error.excludes(index) {
            return;
        }
        let object = self.in_flight.get(index);
        let id = object.remote.id();
        match self
            .services
            .open_remote(id, &self.progress, &ProgressActivity::Working)
        {
            Ok(client) => self.queue.push(id, index, client),
            Err(source) => {
                let error = ReceiveError::remote_open(
                    self.services.remotes_catalog,
                    self.services.policy,
                    object,
                    source,
                );
                self.record_error(index, error);
            }
        }
    }

    fn received(&mut self, index: usize, result: Result<CachePublication, WorkerError>) {
        match result {
            Ok(publication) => {
                self.publications.push(publication);
                self.completed.downloaded += 1;
                self.available(index);
            }
            Err(source) => {
                let error = ReceiveError::from_worker(
                    self.services.remotes_catalog,
                    self.services.policy,
                    self.in_flight.get(index),
                    source,
                );
                if self.passes_absent_objects && error.is_absent_object() {
                    self.in_flight.complete(index);
                    self.error.defer(index, Severity::Remote, error);
                } else {
                    self.record_error(index, error);
                }
            }
        }
    }

    /// Completes the object at `index`, which the cache now holds.
    fn available(&mut self, index: usize) {
        let (object, entries) = self.in_flight.complete(index);
        if let Some(files) = self.files {
            files.credit(&object.oid);
        }
        self.progress.inc(entries);
    }

    fn record_error(&mut self, index: usize, error: ReceiveError) {
        let severity = if error.is_remote() {
            Severity::Remote
        } else {
            Severity::Local
        };
        if self.error.record_ranked(index, severity, error) {
            self.queue.retain_before(index);
        }
    }

    /// Persists collected proofs, best-effort: the objects are already
    /// durably cached.
    fn publish(&mut self) {
        self.services
            .cache_session
            .record_publications(self.services.cache_root, &mut self.publications);
    }
}

impl Drop for Pipeline<'_> {
    /// Reached without draining only while a panic unwinds: spawned
    /// downloads are aborted (see `Spawned`), uncollected completions are
    /// lost, and proofs collected so far are persisted.
    fn drop(&mut self) {
        self.publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::fixtures::{remote_objects, repository, resolved};
    use gat_core::lexical_path::GatPath;
    use gat_core::progress::NoopProgress;

    /// Ingests `count` distinct objects into the cache with proofs.
    fn cached_objects(repo: &crate::Repository, count: usize) -> Vec<Oid> {
        let cache_root = repo.resolved_cache_root().unwrap();
        let cache = cache_root.open_client();
        (0..count)
            .map(|index| {
                let (ingested, _) = cache_root
                    .writer()
                    .ingest(std::io::Cursor::new(format!("cached-{index}")))
                    .unwrap();
                cache.verify(&ingested.oid).unwrap();
                ingested.oid
            })
            .collect()
    }

    fn object(operation: &crate::Operation<'_>, remote: &str, oid: Oid) -> ReceiveObject {
        ReceiveObject::new(
            oid,
            GatPath::parse_canonical("data").unwrap(),
            resolved(operation, remote),
        )
    }

    /// Streams `objects` through `downloader` the way `fetch` does.
    fn download_all(
        mut downloader: Downloader<'_>,
        objects: impl IntoIterator<Item = ReceiveObject>,
    ) -> Result<DownloadOutcome, Box<DownloadFailure>> {
        for object in objects {
            downloader = downloader.download(object)?;
        }
        downloader.finish()
    }

    #[test]
    fn a_fully_cached_fetch_verifies_once_per_in_flight_span() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let remote = tempfile::tempdir().unwrap();
        let (_tmp, repo) =
            repository(&[("origin", test_support_git::file_remote_url(remote.path()))]);
        let in_flight = 2 * VERIFICATION_BATCH;
        let count = 2 * in_flight + 7;
        let oids = cached_objects(&repo, count);
        let limits = crate::ExecutionLimits::for_test(in_flight, 4096, 8, 4);
        let mut operation =
            crate::DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits)
                .unwrap()
                .finish_selection();
        let objects: Vec<_> = oids
            .iter()
            .map(|oid| object(&operation, "origin", *oid))
            .collect();
        let before = gat_io::cache_proof_test_support::snapshot().proof_lookup_requests;
        let outcome = download_all(
            operation.downloader(ProgressHandle::default()).unwrap(),
            objects,
        )
        .unwrap();
        assert_eq!(outcome.downloaded, 0);
        let lookups = gat_io::cache_proof_test_support::snapshot().proof_lookup_requests - before;
        assert_eq!(
            lookups,
            count.div_ceil(in_flight),
            "with nothing downloading, cached objects are verified a full span at a time"
        );
    }

    /// While a download runs, a smaller batch is verified as soon as it is
    /// complete, so later cache misses start without waiting for the span.
    #[test]
    fn verification_starts_a_smaller_batch_while_downloads_run() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(0);
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let objects: Vec<_> = (0..VERIFICATION_BATCH)
            .map(|index| {
                let oid = Oid::from_bytes(*blake3::hash(&index.to_le_bytes()).as_bytes());
                object(&operation, "origin", oid)
            })
            .collect();
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        for object in objects {
            downloader
                .unverified
                .push(downloader.in_flight.admit(object));
        }
        let keep = downloader.services.limits.transfer.in_flight.get() - 1;
        assert!(
            !downloader.verification_due(keep, false),
            "nothing downloads yet"
        );
        let (_hold, held) = tokio::sync::oneshot::channel::<()>();
        downloader.spawned.spawn(async move {
            let _ = held.await;
            Completion::from((0, Err(WorkerError::Cancelled)))
        });
        assert!(downloader.verification_due(keep, false));
    }

    #[test]
    fn a_failed_open_is_reused_by_later_downloads_in_the_same_operation() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let file = tempfile::NamedTempFile::new().unwrap();
        let (_tmp, repo) =
            repository(&[("broken", test_support_git::file_remote_url(file.path()))]);
        let mut operation =
            crate::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
        let before = crate::remote_session::test_support::remote_opens();
        // A pipeline stops opening remotes after its first error. Start a
        // fresh pipeline each time so every object attempts the same open.
        for tag in 0..3 {
            let object = object(&operation, "broken", Oid::from_bytes([tag; 32]));
            let result = download_all(
                operation.downloader(ProgressHandle::default()).unwrap(),
                [object],
            );
            assert!(
                matches!(
                    result.as_ref().map_err(AsRef::as_ref),
                    Err(DownloadFailure {
                        source: ReceiveError::RemoteOpen { .. },
                        completed: DownloadOutcome {
                            recovered: 0,
                            downloaded: 0
                        }
                    })
                ),
                "{result:?}"
            );
        }
        assert_eq!(
            crate::remote_session::test_support::remote_opens() - before,
            1
        );
    }

    fn proof_rows() -> usize {
        gat_io::cache_proof_test_support::snapshot().proof_mutation_rows
    }

    /// A file remote holding `count` objects, and a repository using it.
    struct Fixture {
        _remote: tempfile::TempDir,
        tmp: crate::test_harness::TestRepo,
        repo: crate::Repository,
        oids: Vec<Oid>,
    }

    fn fixture(count: usize) -> Fixture {
        let remote = tempfile::tempdir().unwrap();
        let oids = remote_objects(
            remote.path(),
            (0..count).map(|index| format!("remote-{index}")),
        );
        let (tmp, repo) =
            repository(&[("origin", test_support_git::file_remote_url(remote.path()))]);
        Fixture {
            _remote: remote,
            tmp,
            repo,
            oids,
        }
    }

    fn cached(repo: &crate::Repository, oid: &Oid) -> bool {
        repo.resolved_cache_root().unwrap().presence().contains(oid)
    }

    #[test]
    fn a_full_window_of_copies_downloads_before_the_walk_finishes() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(1);
        let oid = fixture.oids[0];
        let limits = crate::ExecutionLimits::for_test(4, 1, 1, 1);
        let mut operation =
            crate::DesiredOperation::acquire_with_limits(&fixture.repo, &NoopProgress, limits)
                .unwrap()
                .finish_selection();
        let first = object(&operation, "origin", oid);
        let mut downloader = operation
            .downloader(ProgressHandle::default())
            .unwrap()
            .download(first)
            .unwrap();
        for _ in 1..limits.transfer.in_flight.get() {
            downloader = downloader.share_path(oid).unwrap();
        }
        assert!(downloader.0.unverified.is_empty());
        assert!(!downloader.0.spawned.is_idle() || cached(&fixture.repo, &oid));
        let outcome = downloader.share_path(oid).unwrap().finish().unwrap();
        assert_eq!(outcome.downloaded, 1);
        assert!(cached(&fixture.repo, &oid));
    }

    /// Two failing remotes behind working ones: whatever the in-flight
    /// limit, the earlier failure is reported, every object before it is
    /// received, and everything received is published.
    #[test]
    fn failures_report_the_lowest_index_and_publish_what_was_received() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let remote = tempfile::tempdir().unwrap();
        let broken = tempfile::NamedTempFile::new().unwrap();
        let oids = remote_objects(remote.path(), (0..6).map(|index| format!("object-{index}")));
        // Objects 2 and 4 route to remotes that cannot be opened.
        let routes = ["origin", "origin", "early", "origin", "late", "origin"];
        let mut errors = Vec::new();
        for in_flight in [1, 2, 3, 8] {
            let (_tmp, repo) = repository(&[
                ("origin", test_support_git::file_remote_url(remote.path())),
                ("early", test_support_git::file_remote_url(broken.path())),
                ("late", test_support_git::file_remote_url(broken.path())),
            ]);
            let limits = crate::ExecutionLimits::for_test(in_flight, 4096, 8, 4);
            let mut operation =
                crate::DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits)
                    .unwrap()
                    .finish_selection();
            let objects: Vec<_> = oids
                .iter()
                .zip(routes)
                .map(|(oid, remote)| object(&operation, remote, *oid))
                .collect();
            let rows = proof_rows();
            let error = download_all(
                operation.downloader(ProgressHandle::default()).unwrap(),
                objects,
            )
            .unwrap_err();
            let received: Vec<_> = oids.iter().filter(|oid| cached(&repo, oid)).collect();
            assert!(
                received.starts_with(&[&oids[0], &oids[1]]),
                "every object before the failure is received (limit {in_flight})"
            );
            assert_eq!(proof_rows() - rows, received.len(), "limit {in_flight}");
            assert_eq!(
                error.completed.downloaded,
                received.len(),
                "limit {in_flight}"
            );
            errors.push(error.to_string());
        }
        assert!(errors[0].contains("early"), "{}", errors[0]);
        assert!(
            errors.iter().all(|error| *error == errors[0]),
            "the lowest-index failure is reported for every limit: {errors:?}"
        );
    }

    fn remote_failure() -> WorkerError {
        WorkerError::HashMismatch {
            actual: Oid::from_bytes([0xab; 32]),
        }
    }

    fn local_failure() -> WorkerError {
        WorkerError::Cache(gat_io::CacheError::TempFileUnavailable {
            path: std::path::PathBuf::from("objects"),
            source: std::io::Error::other("injected cache failure"),
        })
    }

    /// Two started downloads fail, `failures[index]` for each input index,
    /// completing in `order`: the first completion is collected before the
    /// second download is released, so the order is exact.
    fn two_failed_downloads(failures: [fn() -> WorkerError; 2], order: [usize; 2]) -> ReceiveError {
        let fixture = fixture(0);
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let objects: Vec<_> = [0x01, 0x02]
            .map(|tag| object(&operation, "origin", Oid::from_bytes([tag; 32])))
            .into();
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        let mut releases = Vec::new();
        for (object, failure) in objects.into_iter().zip(failures) {
            let index = downloader.in_flight.admit(object);
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            downloader.spawned.spawn(async move {
                let _ = released.await;
                Completion::from((index, Err(failure())))
            });
            releases.push(Some(release));
        }
        let [first, second] = order;
        releases[first].take().unwrap().send(()).unwrap();
        let completion = tokio::runtime::Handle::current()
            .block_on(downloader.spawned.next())
            .unwrap();
        assert!(
            matches!(&completion, Completion::Received((index, _)) if *index == first),
            "the released download completes first"
        );
        downloader.process(completion);
        releases[second].take().unwrap().send(()).unwrap();
        downloader.finish().unwrap_err().source
    }

    /// A local failure is reported over a remote one whether it belongs to
    /// the lower or the higher input index, and whichever completes first,
    /// so a caller that tolerates remote failures never loses it.
    #[test]
    fn a_local_failure_is_reported_over_a_concurrent_remote_failure() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let remote_then_local: [fn() -> WorkerError; 2] = [remote_failure, local_failure];
        let local_then_remote: [fn() -> WorkerError; 2] = [local_failure, remote_failure];
        for (name, failures) in [
            ("remote at index 0", remote_then_local),
            ("local at index 0", local_then_remote),
        ] {
            for order in [[0, 1], [1, 0]] {
                let error = two_failed_downloads(failures, order);
                assert!(
                    matches!(error, ReceiveError::Cache(_)),
                    "{name}, completion order {order:?}: {error:?}"
                );
                assert!(!error.is_remote());
            }
        }
    }

    /// With remote failures only, the lowest-index one is reported in either
    /// completion order.
    #[test]
    fn remote_failures_alone_report_the_lowest_index_in_either_completion_order() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let lower: fn() -> WorkerError = remote_failure;
        let higher: fn() -> WorkerError =
            || WorkerError::Remote(gat_io::RemoteError::MissingFileRoot);
        for order in [[0, 1], [1, 0]] {
            let error = two_failed_downloads([lower, higher], order);
            assert!(
                matches!(error, ReceiveError::HashMismatch { .. }),
                "completion order {order:?}: {error:?}"
            );
        }
    }

    /// Once a failure is collected, a download queued behind it never starts,
    /// although its slot is free.
    #[test]
    fn a_collected_failure_drops_the_downloads_queued_behind_it() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(1);
        let later = fixture.oids[0];
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let [failing, queued] =
            [Oid::from_bytes([1; 32]), later].map(|oid| object(&operation, "origin", oid));
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        let failing = downloader.in_flight.admit(failing);
        let queued = downloader.in_flight.admit(queued);
        downloader.enqueue(queued);
        assert!(!downloader.queue.is_empty());

        downloader.process(Completion::from((failing, Err(remote_failure()))));

        let error = downloader.finish().unwrap_err();
        assert!(matches!(error.source, ReceiveError::HashMismatch { .. }));
        assert_eq!(error.completed, DownloadOutcome::default());
        assert!(!cached(&fixture.repo, &later));
    }

    /// Cancellation with downloads still queued starts none of them.
    #[test]
    fn cancellation_while_queued_starts_no_download() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(3);
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let objects: Vec<_> = fixture
            .oids
            .iter()
            .map(|oid| object(&operation, "origin", *oid))
            .collect();
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        for object in objects {
            downloader
                .unverified
                .push(downloader.in_flight.admit(object));
        }
        downloader.verify();
        finish_verifications(&mut downloader);
        assert!(!downloader.queue.is_empty());
        downloader.services.remote_executor.cancellation().cancel();
        assert!(matches!(
            downloader.finish().unwrap_err().source,
            ReceiveError::Cancelled
        ));
        assert!(fixture.oids.iter().all(|oid| !cached(&fixture.repo, oid)));
    }

    /// Cancellation while downloads run drains them and publishes whatever
    /// they received before reporting cancellation.
    #[test]
    fn cancellation_while_active_drains_and_publishes_received_objects() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(3);
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let objects: Vec<_> = fixture
            .oids
            .iter()
            .map(|oid| object(&operation, "origin", *oid))
            .collect();
        let rows = proof_rows();
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        for object in objects {
            downloader
                .unverified
                .push(downloader.in_flight.admit(object));
        }
        downloader.verify();
        finish_verifications(&mut downloader);
        downloader.start_downloads();
        assert!(!downloader.spawned.is_idle());
        downloader.services.remote_executor.cancellation().cancel();
        assert!(matches!(
            downloader.finish().unwrap_err().source,
            ReceiveError::Cancelled
        ));
        let received = fixture
            .oids
            .iter()
            .filter(|oid| cached(&fixture.repo, oid))
            .count();
        assert_eq!(proof_rows() - rows, received);
    }

    /// Cancellation before pending objects are verified verifies nothing.
    #[test]
    fn cancellation_before_verification_verifies_nothing() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(3);
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let objects: Vec<_> = fixture
            .oids
            .iter()
            .map(|oid| object(&operation, "origin", *oid))
            .collect();
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap();
        for object in objects {
            downloader = downloader.download(object).unwrap();
        }
        let mut downloader = downloader.0;
        assert_eq!(downloader.unverified.len(), 3, "a partial batch waits");
        let lookups = gat_io::cache_proof_test_support::snapshot().proof_lookup_requests;
        downloader.services.remote_executor.cancellation().cancel();
        assert!(matches!(
            downloader.finish().unwrap_err().source,
            ReceiveError::Cancelled
        ));
        assert_eq!(
            gat_io::cache_proof_test_support::snapshot().proof_lookup_requests,
            lookups
        );
    }

    /// Collects completions until every started verification has ended.
    fn finish_verifications(downloader: &mut Pipeline<'_>) {
        while downloader.active_verifications != 0 {
            let completion = tokio::runtime::Handle::current()
                .block_on(downloader.spawned.next())
                .unwrap();
            downloader.process(completion);
        }
    }

    #[cfg(unix)]
    fn fs_verifications() -> usize {
        gat_io::cache_proof_test_support::snapshot().fs_verifications
    }

    /// A failed batch still identifies the failing path without retrying
    /// any object. Cancellation during verification stops further work.
    ///
    /// Unix only: the shard obstruction fails lookup with `ENOTDIR`, while
    /// Windows reports the object as missing, so no verification fails.
    #[test]
    #[cfg(unix)]
    fn a_failed_batch_keeps_its_error_position_without_reverification() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for cancel in [false, true] {
            let fixture = fixture(0);
            let cache_root = fixture.repo.resolved_cache_root().unwrap();
            let shard = |oid: &Oid| {
                cache_root
                    .object_path_for_test(oid)
                    .parent()
                    .unwrap()
                    .to_owned()
            };
            let cached = cached_objects(&fixture.repo, 1)[0];
            let broken = [0xee, 0xdd]
                .map(|tag| Oid::from_bytes([tag; 32]))
                .into_iter()
                .find(|oid| shard(oid) != shard(&cached))
                .unwrap();
            std::fs::create_dir_all(shard(&broken).parent().unwrap()).unwrap();
            std::fs::write(shard(&broken), b"not a shard directory").unwrap();
            let mut operation =
                crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress)
                    .unwrap();
            let objects: Vec<_> = [cached, broken, Oid::from_bytes([0xcc; 32])]
                .into_iter()
                .zip(["cached", "broken", "later"])
                .map(|(oid, path)| {
                    ReceiveObject::new(
                        oid,
                        GatPath::parse_canonical(path).unwrap(),
                        resolved(&operation, "origin"),
                    )
                })
                .collect();
            let broken_path = objects[1].representative_path.clone();
            let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
            for object in objects {
                downloader
                    .unverified
                    .push(downloader.in_flight.admit(object));
            }
            if cancel {
                downloader.services.remote_executor.cancellation().cancel();
            }
            let before = fs_verifications();
            downloader.verify();
            let verified = fs_verifications() - before;
            let result = downloader.finish();
            assert_eq!(verified, 3, "each object is checked once");
            if cancel {
                assert!(
                    matches!(
                        result.as_ref().map_err(AsRef::as_ref),
                        Err(DownloadFailure {
                            source: ReceiveError::Cancelled,
                            ..
                        })
                    ),
                    "{result:?}"
                );
            } else {
                assert!(
                    matches!(
                        result.as_ref().map_err(AsRef::as_ref),
                        Err(DownloadFailure {
                            source: ReceiveError::Cache(error),
                            ..
                        }) if error.path == broken_path
                    ),
                    "{result:?}"
                );
            }
        }
    }

    /// A downloader dropped without finishing still publishes the objects
    /// it collected.
    #[test]
    fn dropping_a_downloader_publishes_collected_objects() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(3);
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let objects: Vec<_> = fixture
            .oids
            .iter()
            .map(|oid| object(&operation, "origin", *oid))
            .collect();
        let rows = proof_rows();
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        for object in objects {
            downloader
                .unverified
                .push(downloader.in_flight.admit(object));
        }
        downloader.verify();
        while !downloader.queue.is_empty() || !downloader.spawned.is_idle() {
            downloader.start_downloads();
            if let Some(completion) =
                tokio::runtime::Handle::current().block_on(downloader.spawned.next())
            {
                downloader.process(completion);
            }
        }
        assert_eq!(downloader.publications.len(), 3);
        assert_eq!(proof_rows(), rows, "publications wait for a batch");
        drop(downloader);
        assert_eq!(proof_rows() - rows, 3);
    }

    /// With the span full behind a slow oldest download, later cache misses
    /// are verified and started while it runs instead of waiting for it or
    /// for a full batch, also under a tiny in-flight limit.
    #[test]
    fn misses_behind_a_slow_oldest_download_start_while_it_runs() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for in_flight in [2, 4, 64] {
            let fixture = fixture(in_flight);
            let limits = crate::ExecutionLimits::for_test(in_flight, 4096, 8, 4);
            let mut operation =
                crate::DesiredOperation::acquire_with_limits(&fixture.repo, &NoopProgress, limits)
                    .unwrap()
                    .finish_selection();
            let objects: Vec<_> = fixture
                .oids
                .iter()
                .map(|oid| object(&operation, "origin", *oid))
                .collect();
            let mut downloader = operation.downloader(ProgressHandle::default()).unwrap();
            // The oldest object's download is in flight and does not finish.
            let mut objects = objects.into_iter();
            let first = objects.next().unwrap();
            let oid = first.oid;
            downloader.0.in_flight.admit(first);
            let (_hold, held) = tokio::sync::oneshot::channel::<()>();
            downloader.0.spawned.spawn(async move {
                let _ = held.await;
                Completion::from((0, Err(WorkerError::Cancelled)))
            });
            // Inside the runtime a blocking wait would panic immediately.
            // Filling a window of references must leave every other slot free.
            let mut downloader = runtime.block_on(async move {
                for _ in 1..in_flight {
                    downloader = downloader.share_path(oid).unwrap();
                }
                downloader.0
            });
            assert_eq!(downloader.in_flight.len(), 1);
            for object in objects {
                downloader
                    .unverified
                    .push(downloader.in_flight.admit(object));
            }
            let keep = in_flight - 1;
            assert!(
                downloader.verification_due(keep, false),
                "the coordinator is about to block with misses unverified (limit {in_flight})"
            );
            downloader.verify();
            assert!(downloader.unverified.is_empty());
            finish_verifications(&mut downloader);
            downloader.start_downloads();
            // Four transfers per remote may run; the slow one holds no lease.
            if in_flight - 1 <= 4 {
                assert!(
                    downloader.queue.is_empty(),
                    "every later miss started beside the slow download (limit {in_flight})"
                );
            }
        }
    }

    /// Later objects complete and make room for more than a full window
    /// behind a first download that never finishes on its own.
    #[test]
    fn objects_beyond_the_limit_download_behind_a_held_first_object() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let limits = crate::ExecutionLimits::for_test(4, 4096, 8, 4);
        let count = 3 * limits.transfer.in_flight.get();
        let fixture = fixture(count);
        let mut operation =
            crate::DesiredOperation::acquire_with_limits(&fixture.repo, &NoopProgress, limits)
                .unwrap()
                .finish_selection();
        let objects: Vec<_> = fixture
            .oids
            .iter()
            .map(|oid| object(&operation, "origin", *oid))
            .collect();
        let held = object(&operation, "origin", Oid::from_bytes([0xee; 32]));
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap();
        let (_, publication) = downloader
            .0
            .cache_writer
            .ingest(std::io::Cursor::new("held"))
            .unwrap();
        downloader.0.in_flight.admit(held);
        // A stalled walk fails the held download instead of hanging the test.
        let (release, released) = std::sync::mpsc::channel::<()>();
        downloader.0.spawned.spawn(async move {
            let finished = tokio::task::spawn_blocking(move || {
                released.recv_timeout(std::time::Duration::from_secs(30))
            });
            let result = finished.await.unwrap();
            Completion::from((
                0,
                result
                    .map(|()| publication)
                    .map_err(|_| WorkerError::Cancelled),
            ))
        });

        for object in objects {
            downloader = downloader.download(object).unwrap();
        }

        assert!(downloader.0.in_flight.contains(0));
        release.send(()).unwrap();
        assert_eq!(downloader.finish().unwrap().downloaded, count + 1);
    }

    /// A batch ends after its last status, and still brings its proofs.
    #[test]
    fn finishing_waits_for_the_proofs_of_a_batch_without_unfinished_objects() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(0);
        let cache_root = fixture.repo.resolved_cache_root().unwrap();
        let (ingested, _) = cache_root.writer().ingest(&b"unproven"[..]).unwrap();
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let hit = object(&operation, "origin", ingested.oid);
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        let index = downloader.in_flight.admit(hit);
        let verified = downloader
            .services
            .cache_session
            .prepare_fresh_verification(downloader.services.cache_root, vec![ingested.oid])
            .verify(
                |_, status| assert_eq!(status, ObjectVerification::Valid),
                || false,
            );
        downloader.active_verifications = 1;
        downloader.spawned.spawn_reporting(|reporter| async move {
            reporter.report(Completion::Status(index, ObjectVerification::Valid));
            // sleep-ok: only gives a drain that does not wait time to end first.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Completion::Verified {
                indices: vec![index],
                result: Ok(verified),
            }
        });
        let rows = proof_rows();
        downloader.finish().unwrap();
        assert_eq!(proof_rows() - rows, 1);
    }

    /// A miss downloads while another object of its batch is still hashed.
    #[test]
    fn a_miss_downloads_while_its_batch_still_hashes_another_object() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(1);
        let cache_root = fixture.repo.resolved_cache_root().unwrap();
        // Without a proof, the cached object must be hashed.
        let (ingested, _) = cache_root.writer().ingest(&b"unproven"[..]).unwrap();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let _hashing = gat_io::cache_race_test_hooks::install(
            cache_root.object_path_for_test(&ingested.oid),
            move |_| {
                // A stalled download fails the test instead of hanging it.
                let _ = released.recv_timeout(std::time::Duration::from_secs(30));
            },
        );
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let objects = [fixture.oids[0], ingested.oid].map(|oid| object(&operation, "origin", oid));
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        for object in objects {
            downloader
                .unverified
                .push(downloader.in_flight.admit(object));
        }
        downloader.verify();
        while downloader.completed.downloaded == 0 {
            let completion = runtime.block_on(downloader.spawned.next()).unwrap();
            downloader.process(completion);
            downloader.start_downloads();
        }
        assert_eq!(downloader.active_verifications, 1, "the batch still runs");
        release.send(()).unwrap();
        assert_eq!(downloader.finish().unwrap().downloaded, 1);
    }

    /// While a verification batch has yet to run, a queued download still
    /// starts, and the batch's hit counts once it is found.
    #[test]
    fn a_slow_verification_batch_does_not_hold_up_a_queued_download() {
        #[derive(Default)]
        struct Counter(std::sync::atomic::AtomicU64);
        impl gat_core::progress::ActivityBackend for Counter {
            fn inc(&self, delta: u64) {
                self.0
                    .fetch_add(delta, std::sync::atomic::Ordering::Relaxed);
            }
            fn set_activity(&self, _: &ProgressActivity) {}
            fn finish(&self) {}
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(1);
        let cached = cached_objects(&fixture.repo, 1)[0];
        let limits = crate::ExecutionLimits::for_test(8, 1, 1, 1);
        let mut operation =
            crate::DesiredOperation::acquire_with_limits(&fixture.repo, &NoopProgress, limits)
                .unwrap()
                .finish_selection();
        let remote = resolved(&operation, "origin").id();
        let missing = object(&operation, "origin", fixture.oids[0]);
        let hit = object(&operation, "origin", cached);
        let counter = std::sync::Arc::new(Counter::default());
        let task = gat_core::progress::ProgressTask::from_backend(counter.clone());
        let mut downloader = operation.downloader(task.handle()).unwrap().0;
        let executor = downloader.services.remote_executor;

        let lease = executor.try_transfer(remote, 1).unwrap();
        downloader.admit(missing).unwrap();
        downloader.verify();
        finish_verifications(&mut downloader);
        downloader.start_downloads();
        assert!(!downloader.queue.is_empty(), "the download waits for room");

        let workers = executor.hold_local_workers();
        downloader
            .unverified
            .push(downloader.in_flight.admit_for(hit, 3));
        downloader.verify();
        assert_eq!(downloader.active_verifications, 1);
        drop(lease);
        downloader.start_downloads();
        assert!(downloader.queue.is_empty(), "the download starts meanwhile");
        assert_eq!(downloader.active_verifications, 1);

        drop(workers);
        assert_eq!(downloader.finish().unwrap().downloaded, 1);
        assert_eq!(counter.0.load(std::sync::atomic::Ordering::Relaxed), 1 + 3);
    }

    /// A verification batch collected between searches adds its misses to the
    /// recovery that is already running.
    #[test]
    fn misses_found_while_recovering_are_recovered_too() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(2);
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let objects: Vec<_> = fixture
            .oids
            .iter()
            .map(|oid| object(&operation, "origin", *oid).with_worktree_recovery())
            .collect();
        std::fs::write(fixture.tmp.path().join("later.bin"), "remote-1").unwrap();
        let mut lock = gat_core::lock::Lock::default();
        lock.entries.push(gat_core::lock::Entry {
            path: gat_core::lexical_path::GatPath::parse_canonical("later.bin").unwrap(),
            oid: fixture.oids[1],
        });
        let lock = gat_io::lock_test_support::validated_lock(&lock);
        let selection = gat_core::selection::Selection::root();
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        downloader.search(gat_io::RecoverySources::from_lock(
            downloader.services.recovery_source(),
            &lock,
            &selection,
            None,
        ));
        for object in objects {
            downloader.in_flight.admit(object);
        }
        let verified = downloader
            .services
            .cache_session
            .prepare_fresh_verification(downloader.services.cache_root, vec![fixture.oids[1]])
            .verify(
                |_, status| assert_eq!(status, ObjectVerification::Missing),
                || false,
            );
        downloader.active_verifications = 1;
        downloader.spawned.spawn_reporting(|reporter| {
            reporter.report(Completion::Verified {
                indices: vec![1],
                result: Ok(verified),
            });
            std::future::pending()
        });
        downloader.recoverable.push(0);

        downloader.recover();

        assert!(downloader.recoverable.is_empty());
        assert_eq!(downloader.completed.recovered, 1);
        assert!(cached(&fixture.repo, &fixture.oids[1]));
        assert!(
            downloader.sources.is_some(),
            "recovery evidence is still merged when the pipeline drains"
        );
    }

    /// A publish that panics has already taken its proofs, so the drop
    /// guard's release while that panic unwinds records nothing again; a
    /// second panic during unwinding would abort the process.
    #[test]
    fn a_panicking_publish_is_not_retried_by_the_drop_guard() {
        use crate::cache_session::test_support::{panic_on_next_record, record_calls};
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let fixture = fixture(0);
        let mut operation =
            crate::acquire_operation_without_desired_state(&fixture.repo, &NoopProgress).unwrap();
        let mut downloader = operation.downloader(ProgressHandle::default()).unwrap().0;
        let (_, publication) = downloader
            .cache_writer
            .ingest(std::io::Cursor::new("downloaded"))
            .unwrap();
        downloader.publications.push(publication);
        let calls = record_calls();
        panic_on_next_record();

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            downloader.publish();
        }));

        assert!(unwound.is_err());
        assert_eq!(record_calls() - calls, 1, "the guard did not publish again");
    }
}
