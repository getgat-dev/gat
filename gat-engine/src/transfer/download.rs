//! The streaming download coordinator behind `fetch` and `pull`.
//!
//! Workers verify cached objects in batches. For current paths in a pull,
//! they also try matching working files before a miss queues for download.
//! Started downloads run independently of subsequent local checks. A batch
//! is verified when the coordinator would otherwise block on a full span,
//! when it drains, after a failure, or, while downloads run or wait, once
//! [`ACTIVE_VERIFY_BATCH`] objects are pending, so later misses join running
//! downloads soon.
//!
//! While idle, amortize the proof lookup and worker dispatch over a full
//! window. Count repeated paths toward that bound too, so a walk with
//! few distinct objects cannot postpone all transfers until the end.

use super::failure::{LowestFailure, Severity};
use super::in_flight::InFlight;
use super::receive::{ReceiveObject, Received, WorkerError, start_receives};
use super::spawned::Spawned;
use super::{ReceiveError, Routing, TransferCacheOperation, TransferFiles, TransferServices};
use crate::remote_executor::TransferQueue;
use gat_core::oid::Oid;
use gat_core::progress::{ProgressActivity, ProgressHandle};
use gat_io::{CachePublication, CacheWriter, ObjectVerification, RemoteClient};

/// Objects verified against the cache together while downloads run or wait,
/// so later cache misses join them soon; see the module documentation.
const ACTIVE_VERIFY_BATCH: usize = 128;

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
/// At most [`crate::limits::TransferLimits::in_flight`] objects stay
/// admitted. Downloads run as spawned tasks that progress independently of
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
/// lowest failing index is seen only when its download had already started.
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
    sources: Option<gat_io::RecoverySources<'op>>,
    in_flight: InFlight<ReceiveObject, ()>,
    /// Admitted indices awaiting cache verification, in input order. It is
    /// always verified whole and in order, so misses reach each remote's
    /// download queue in increasing index order, as [`TransferQueue`]
    /// requires.
    unverified: Vec<usize>,
    queue: TransferQueue<RemoteClient>,
    spawned: Spawned<Received>,
    publications: Vec<CachePublication>,
    completed: DownloadOutcome,
    error: LowestFailure<ReceiveError>,
    progress: ProgressHandle,
    files: Option<&'op TransferFiles<'op>>,
}

/// Keep local completion out of order, but admit remote requests in the
/// same order as the input, even when corrupt objects need no local check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DownloadStep {
    Recover,
    Download,
    Done,
}

impl<'op> Downloader<'op> {
    pub(crate) fn new(services: TransferServices<'op>, progress: ProgressHandle) -> Self {
        Self(Box::new(Pipeline {
            cache_writer: services.cache_root.writer(),
            sources: None,
            services,
            in_flight: InFlight::default(),
            unverified: Vec::new(),
            queue: TransferQueue::default(),
            spawned: Spawned::default(),
            publications: Vec::new(),
            completed: DownloadOutcome::default(),
            error: LowestFailure::default(),
            progress,
            files: None,
        }))
    }

    /// Track which objects have already contributed their paths to a
    /// shared counter. Hits can be reported by the verification workers.
    #[must_use]
    pub(crate) fn for_files(mut self, files: &'op TransferFiles<'op>) -> Self {
        self.0.files = Some(files);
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
        self.0.sources =
            Some(view.checkout_sources(self.0.services.recovery_source(), selection, policy));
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
            |object| object.oid == oid,
        ) {
            pipeline.make_room(true)?;
        }
        Ok(self)
    }

    /// Admits `object`, which callers deduplicate by OID, and returns the
    /// downloader once fewer than the in-flight limit remain admitted.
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

impl Pipeline<'_> {
    fn admit(&mut self, object: ReceiveObject) -> Result<(), Box<DownloadFailure>> {
        let entries = object.entries;
        let index = self.in_flight.admit_for(object, entries);
        if index == 0 {
            self.progress.set_activity(ProgressActivity::Working);
        }
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_admission(self.in_flight.len());
        match self
            .services
            .validate_remote(&self.in_flight.get(index).remote)
        {
            Ok(()) => self.unverified.push(index),
            Err(error) => self.record_error(index, ReceiveError::Identity(error)),
        }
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
        if self.stopping() {
            return Err(Box::new(self.failure()));
        }
        debug_assert_eq!(self.in_flight.len(), 0, "every admitted object completes");
        Ok(self.completed)
    }

    /// Capture the count after draining, including concurrently completed work.
    fn failure(&mut self) -> DownloadFailure {
        DownloadFailure {
            completed: self.completed,
            source: self.error.take_or(|| ReceiveError::Cancelled),
        }
    }

    /// Finishes every started download, then releases queued places and
    /// persists collected proofs.
    fn drain(&mut self) {
        self.advance(0, true);
        self.release();
        self.services
            .cache_session
            .finish_recovery(self.sources.take());
    }

    fn stopping(&self) -> bool {
        self.error.is_set() || self.services.remote_executor.is_cancelled()
    }

    /// Collects downloads, verifies and starts ready work until at most
    /// `keep` objects remain admitted, or after a failure or cancellation
    /// until every started download finished. Blocks on the runtime only
    /// while it must wait: a fully cached fetch never enters it, and
    /// admission below the limit costs no runtime entry. Verification runs
    /// here, on the coordinator, because it can open a remote, whose
    /// readiness check blocks on the runtime.
    fn advance(&mut self, keep: usize, flush: bool) {
        // A long run of references should start any pending downloads.
        // Keep walking while those downloads run and object slots remain.
        let verification_limit = if flush { 0 } else { keep };
        loop {
            self.collect_ready();
            self.start_downloads();
            self.in_flight.retire(|_, ()| {});
            if self.verification_due(verification_limit) {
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
            let next = tokio::runtime::Handle::current().block_on(self.spawned.next());
            if let Some((index, result)) = next {
                self.received(index, result);
            }
        }
        if self.publications.len() >= gat_io::VERIFY_WINDOW {
            self.publish();
        }
    }

    fn collect_ready(&mut self) {
        while let Some((index, result)) = self.spawned.try_next() {
            self.received(index, result);
        }
    }

    /// Fails queued downloads as cancelled after cancellation, and otherwise
    /// starts every download admission allows.
    fn start_downloads(&mut self) {
        let frontier = self.error.frontier().unwrap_or(usize::MAX);
        let objects = &self.in_flight;
        let cancelled = start_receives(
            &mut self.queue,
            self.services.remote_executor,
            frontier,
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
    fn verification_due(&mut self, keep: usize) -> bool {
        if self.services.remote_executor.is_cancelled() {
            return false;
        }
        if let Some(frontier) = self.error.frontier() {
            self.unverified.retain(|index| *index < frontier);
        }
        if self.unverified.is_empty() {
            return false;
        }
        let downloading = !self.spawned.is_idle() || !self.queue.is_empty();
        self.error.is_set()
            || self.in_flight.len() > keep
            || (downloading && self.unverified.len() >= ACTIVE_VERIFY_BATCH)
    }

    /// Verifies every pending object; cached ones complete, the rest queue
    /// for download on their remote, opened on first use.
    fn verify(&mut self) {
        let indices = std::mem::take(&mut self.unverified);
        let oids: Vec<_> = indices
            .iter()
            .map(|index| self.in_flight.get(*index).oid)
            .collect();
        let mut statuses = Vec::with_capacity(oids.len());
        let result = self.services.cache_session.verify_unmemoized(
            self.services.cache_root,
            &oids,
            |slot| {
                self.in_flight
                    .credit(indices[slot], &self.progress, self.files);
            },
            &mut statuses,
        );
        if self.services.remote_executor.is_cancelled() {
            return;
        }
        if let Err(source) = result {
            let index = indices[statuses.len()];
            let path = &self.in_flight.get(index).representative_path;
            self.record_error(
                index,
                ReceiveError::cache(TransferCacheOperation::Verify, path, source),
            );
        }
        self.verified(&indices[..statuses.len()], &statuses);
    }

    /// Cache hits finish immediately. Keep all other objects in admission
    /// order, including corrupt entries interleaved with local candidates.
    /// Each remote queue relies on that order when a transfer fails.
    fn verified(&mut self, indices: &[usize], statuses: &[ObjectVerification]) {
        let mut needed = Vec::new();
        for (&index, &status) in indices.iter().zip(statuses) {
            if status == ObjectVerification::Valid {
                self.in_flight.complete(index, ());
            } else {
                let recover = status == ObjectVerification::Missing
                    && self.sources.is_some()
                    && self.in_flight.get(index).allow_recovery;
                let step = if recover {
                    DownloadStep::Recover
                } else {
                    DownloadStep::Download
                };
                needed.push((index, step));
            }
        }

        for batch in needed.chunks_mut(ACTIVE_VERIFY_BATCH) {
            self.collect_ready();
            if self.services.remote_executor.is_cancelled() || self.error.excludes(batch[0].0) {
                break;
            }
            let mut ready = batch
                .iter()
                .position(|&(_, step)| step == DownloadStep::Recover)
                .unwrap_or(batch.len());
            for &(index, _) in &batch[..ready] {
                self.enqueue(index);
            }
            if ready == batch.len() {
                continue;
            }
            if !self.queue.is_empty() {
                self.start_downloads();
            }
            // Opening a remote can fail synchronously. An earlier download
            // can also have finished while we were opening it.
            self.collect_ready();
            if self.services.remote_executor.is_cancelled() || self.error.excludes(batch[ready].0) {
                break;
            }

            let mut sources = self
                .sources
                .take()
                .expect("recovery requires a selected worktree");
            let requests: Vec<_> = batch
                .iter()
                .take_while(|(index, _)| !self.error.excludes(*index))
                .enumerate()
                .filter(|(_, (_, step))| *step == DownloadStep::Recover)
                .map(|(slot, &(index, _))| {
                    let req = self.in_flight.get(index);
                    (slot, req.oid, req.representative_path.clone())
                })
                .collect();
            sources.recover_selected(&self.cache_writer.clone(), requests, |slot, result| {
                if !self.spawned.is_idle() {
                    self.collect_ready();
                }
                let (index, step) = &mut batch[slot];
                *step = self.recovered(*index, result);

                // A later search never holds up a ready prefix. Drain the
                // prefix once, including any intervening corrupt objects.
                let mut queued = false;
                while let Some(&(index, step)) = batch.get(ready) {
                    match step {
                        DownloadStep::Recover => break,
                        DownloadStep::Download => {
                            self.enqueue(index);
                            queued = true;
                        }
                        DownloadStep::Done => {}
                    }
                    ready += 1;
                }
                if queued {
                    self.start_downloads();
                }
                self.error
                    .frontier()
                    .map(|limit| batch.partition_point(|(index, _)| *index < limit))
            });
            self.sources = Some(sources);
        }
    }

    fn recovered(
        &mut self,
        index: usize,
        result: gat_io::CacheResult<Option<CachePublication>>,
    ) -> DownloadStep {
        match result {
            Ok(Some(receipt)) => {
                self.publications.push(receipt);
                self.completed.recovered += 1;
                self.in_flight.credit(index, &self.progress, self.files);
                self.in_flight.complete(index, ());
            }
            Ok(None) => return DownloadStep::Download,
            Err(source) => {
                let path = &self.in_flight.get(index).representative_path;
                self.record_error(
                    index,
                    ReceiveError::cache(TransferCacheOperation::Recover, path, source),
                );
            }
        }
        DownloadStep::Done
    }

    fn enqueue(&mut self, index: usize) {
        if self.services.remote_executor.is_cancelled() || self.error.excludes(index) {
            return;
        }
        let object = self.in_flight.get(index);
        let id = object.remote.id();
        match self.services.open_remote(id, &self.progress) {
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
                self.in_flight.credit(index, &self.progress, self.files);
                self.in_flight.complete(index, ());
            }
            Err(source) => {
                let error = ReceiveError::from_worker(
                    self.services.remotes_catalog,
                    self.services.policy,
                    self.in_flight.get(index),
                    source,
                );
                self.record_error(index, error);
            }
        }
    }

    fn record_error(&mut self, index: usize, error: ReceiveError) {
        let severity = if error.is_remote() {
            Severity::Remote
        } else {
            Severity::Local
        };
        self.error.record_ranked(index, severity, error);
    }

    /// Releases queued admission places and persists collected proofs.
    fn release(&mut self) {
        let executor = self.services.remote_executor;
        drop(self.queue.cancel(executor));
        self.publish();
    }

    /// Persists collected proofs, best-effort: the objects are already
    /// durably cached.
    fn publish(&mut self) {
        self.services
            .cache_session
            .record_publications(self.services.cache_root, &mut self.publications);
    }
}

impl InFlight<ReceiveObject, ()> {
    fn credit(&self, index: usize, progress: &ProgressHandle, files: Option<&TransferFiles<'_>>) {
        if let Some(files) = files {
            files.credit(&self.get(index).oid);
        }
        progress.inc(self.entries(index));
    }
}

impl Drop for Pipeline<'_> {
    /// Reached without draining only while a panic unwinds: spawned
    /// downloads are aborted (see `Spawned`), uncollected completions are
    /// lost, and proofs collected so far are persisted.
    fn drop(&mut self) {
        self.release();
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
        let remote = tempfile::tempdir().unwrap();
        let (_tmp, repo) =
            repository(&[("origin", gat_io::remote_file_url_for_test(remote.path()))]);
        let in_flight = 2 * ACTIVE_VERIFY_BATCH;
        let count = 2 * in_flight + 7;
        let oids = cached_objects(&repo, count);
        let limits = crate::ExecutionLimits::for_test(in_flight, 10_000, 4096, 8, 4);
        let mut operation =
            crate::DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits)
                .unwrap()
                .finish_selection();
        let objects: Vec<_> = oids
            .iter()
            .map(|oid| object(&operation, "origin", *oid))
            .collect();
        let before = gat_io::cache_proof_test_support::snapshot().proof_lookup_requests;
        let outcome =
            download_all(operation.downloader(ProgressHandle::default()), objects).unwrap();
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
        let objects: Vec<_> = (0..ACTIVE_VERIFY_BATCH)
            .map(|index| {
                let oid = Oid::from_bytes(*blake3::hash(&index.to_le_bytes()).as_bytes());
                object(&operation, "origin", oid)
            })
            .collect();
        let mut downloader = operation.downloader(ProgressHandle::default()).0;
        for object in objects {
            downloader
                .unverified
                .push(downloader.in_flight.admit(object));
        }
        let keep = downloader.services.limits.transfer.in_flight.get() - 1;
        assert!(!downloader.verification_due(keep), "nothing downloads yet");
        let (_hold, held) = tokio::sync::oneshot::channel::<()>();
        downloader.spawned.spawn(async move {
            let _ = held.await;
            (0, Err(WorkerError::Cancelled))
        });
        assert!(downloader.verification_due(keep));
    }

    #[test]
    fn a_failed_open_is_reused_by_later_downloads_in_the_same_operation() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let file = tempfile::NamedTempFile::new().unwrap();
        let (_tmp, repo) = repository(&[("broken", gat_io::remote_file_url_for_test(file.path()))]);
        let mut operation =
            crate::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
        let before = crate::remote_session::test_support::remote_opens();
        // A pipeline stops opening remotes after its first error. Start a
        // fresh pipeline each time so every object attempts the same open.
        for tag in 0..3 {
            let object = object(&operation, "broken", Oid::from_bytes([tag; 32]));
            let result = download_all(operation.downloader(ProgressHandle::default()), [object]);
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
        _tmp: crate::test_harness::TestRepo,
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
            repository(&[("origin", gat_io::remote_file_url_for_test(remote.path()))]);
        Fixture {
            _remote: remote,
            _tmp: tmp,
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
        let limits = crate::ExecutionLimits::for_test(4, 1, 1, 1, 1);
        let mut operation =
            crate::DesiredOperation::acquire_with_limits(&fixture.repo, &NoopProgress, limits)
                .unwrap()
                .finish_selection();
        let first = object(&operation, "origin", oid);
        let mut downloader = operation
            .downloader(ProgressHandle::default())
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
                ("origin", gat_io::remote_file_url_for_test(remote.path())),
                ("early", gat_io::remote_file_url_for_test(broken.path())),
                ("late", gat_io::remote_file_url_for_test(broken.path())),
            ]);
            let limits = crate::ExecutionLimits::for_test(in_flight, 10_000, 4096, 8, 4);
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
            let error =
                download_all(operation.downloader(ProgressHandle::default()), objects).unwrap_err();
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
        let mut downloader = operation.downloader(ProgressHandle::default()).0;
        let mut releases = Vec::new();
        for (object, failure) in objects.into_iter().zip(failures) {
            let index = downloader.in_flight.admit(object);
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            downloader.spawned.spawn(async move {
                let _ = released.await;
                (index, Err(failure()))
            });
            releases.push(Some(release));
        }
        let [first, second] = order;
        releases[first].take().unwrap().send(()).unwrap();
        let (index, result) = tokio::runtime::Handle::current()
            .block_on(downloader.spawned.next())
            .unwrap();
        assert_eq!(index, first, "the released download completes first");
        downloader.received(index, result);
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
        let higher: fn() -> WorkerError = || {
            WorkerError::Cache(gat_io::CacheError::SourceUnreadable {
                source: std::io::Error::other("injected remote read failure"),
            })
        };
        for order in [[0, 1], [1, 0]] {
            let error = two_failed_downloads([lower, higher], order);
            assert!(
                matches!(error, ReceiveError::HashMismatch { .. }),
                "completion order {order:?}: {error:?}"
            );
        }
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
        let mut downloader = operation.downloader(ProgressHandle::default()).0;
        for object in objects {
            downloader
                .unverified
                .push(downloader.in_flight.admit(object));
        }
        downloader.verify();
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
        let mut downloader = operation.downloader(ProgressHandle::default()).0;
        for object in objects {
            downloader
                .unverified
                .push(downloader.in_flight.admit(object));
        }
        downloader.verify();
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
        let mut downloader = operation.downloader(ProgressHandle::default());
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
            let mut downloader = operation.downloader(ProgressHandle::default()).0;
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
        let mut downloader = operation.downloader(ProgressHandle::default()).0;
        for object in objects {
            downloader
                .unverified
                .push(downloader.in_flight.admit(object));
        }
        downloader.verify();
        while !downloader.queue.is_empty() || !downloader.spawned.is_idle() {
            downloader.start_downloads();
            if let Some((index, result)) =
                tokio::runtime::Handle::current().block_on(downloader.spawned.next())
            {
                downloader.received(index, result);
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
            let limits = crate::ExecutionLimits::for_test(in_flight, 10_000, 4096, 8, 4);
            let mut operation =
                crate::DesiredOperation::acquire_with_limits(&fixture.repo, &NoopProgress, limits)
                    .unwrap()
                    .finish_selection();
            let objects: Vec<_> = fixture
                .oids
                .iter()
                .map(|oid| object(&operation, "origin", *oid))
                .collect();
            let mut downloader = operation.downloader(ProgressHandle::default());
            // The oldest object's download is in flight and does not finish.
            let mut objects = objects.into_iter();
            let first = objects.next().unwrap();
            let oid = first.oid;
            downloader.0.in_flight.admit(first);
            let (_hold, held) = tokio::sync::oneshot::channel::<()>();
            downloader.0.spawned.spawn(async move {
                let _ = held.await;
                (0, Err(WorkerError::Cancelled))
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
                downloader.verification_due(keep),
                "the coordinator is about to block with misses unverified (limit {in_flight})"
            );
            downloader.verify();
            downloader.start_downloads();
            assert!(downloader.unverified.is_empty());
            // Four transfers per remote may run; the slow one holds no lease.
            if in_flight - 1 <= 4 {
                assert!(
                    downloader.queue.is_empty(),
                    "every later miss started beside the slow download (limit {in_flight})"
                );
            }
        }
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
        let mut downloader = operation.downloader(ProgressHandle::default()).0;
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
