//! Shared remote-to-cache byte movement; coordinators own failure policy.

use super::spawned::Spawned;
use crate::path_policy::ResolvedRemote;
use crate::remote_executor::{RemoteExecutor, TransferQueue};
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_io::{
    CacheError, CacheIngest, CachePublication, CacheWriter, ExpectedIngest, RemoteClient,
    RemoteError, RemoteRead,
};

/// One route-resolved object to receive into the cache, identified for
/// diagnostics by a path that selects it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiveObject {
    pub(super) oid: Oid,
    pub(super) representative_path: GatPath,
    pub(super) remote: ResolvedRemote,
    pub(super) allow_recovery: bool,
    /// Logical items supplied by this object. Usually one object, or
    /// every referring file when a reconciliation owns progress.
    pub(super) entries: u64,
}

impl super::in_flight::Transfer for ReceiveObject {
    type Key = Oid;

    fn key(&self) -> Oid {
        self.oid
    }
}

impl ReceiveObject {
    #[must_use]
    pub const fn new(oid: Oid, representative_path: GatPath, remote: ResolvedRemote) -> Self {
        Self {
            oid,
            representative_path,
            remote,
            allow_recovery: false,
            entries: 1,
        }
    }

    /// Credit all referring paths to one transfer.
    #[must_use]
    pub const fn for_paths(mut self, count: u64) -> Self {
        self.entries = count;
        self
    }

    /// The current tracked path may supply this exact object before download.
    #[must_use]
    pub const fn with_worktree_recovery(mut self) -> Self {
        self.allow_recovery = true;
        self
    }
}

/// A receive worker's raw failure; coordinators classify it as a
/// [`super::ReceiveError`] for the object it was receiving.
#[derive(Debug)]
pub(super) enum WorkerError {
    Cancelled,
    Remote(RemoteError),
    Cache(CacheError),
    HashMismatch { actual: Oid },
    Task(tokio::task::JoinError),
}

impl From<crate::remote_executor::LocalTransferError> for WorkerError {
    fn from(error: crate::remote_executor::LocalTransferError) -> Self {
        match error {
            crate::remote_executor::LocalTransferError::Cancelled => Self::Cancelled,
            crate::remote_executor::LocalTransferError::Task(source) => Self::Task(source),
        }
    }
}

/// Exactly one representation owns the received body at any point.
#[allow(
    clippy::large_enum_variant,
    reason = "One body moves through the already-boxed network future; boxing the ingest adds a per-object allocation"
)]
enum ReceiveBody {
    /// Nothing is staged yet; a body that ends within its first chunk is
    /// staged and published by one local task.
    Unstaged(CacheWriter),
    Staged(CacheIngest),
}

impl ReceiveBody {
    fn into_ingest(self) -> Result<CacheIngest, CacheError> {
        match self {
            Self::Unstaged(cache) => cache.begin_ingest(),
            Self::Staged(ingest) => Ok(ingest),
        }
    }

    fn append(self, bytes: &[u8]) -> Result<Self, CacheError> {
        let mut ingest = self.into_ingest()?;
        ingest.append(bytes)?;
        Ok(Self::Staged(ingest))
    }

    fn finish(self, oid: Oid) -> Result<ExpectedIngest, CacheError> {
        self.into_ingest()?.finish(oid)
    }
}

/// A spawned receive's outcome for the object at its input index.
pub(super) type Received = (usize, Result<CachePublication, WorkerError>);

/// After cancellation, removes every queued receive without starting it and
/// returns their input indices, which the caller fails as cancelled.
/// Otherwise starts every queued receive below `frontier` that transfer
/// admission allows, receiving object `oid(index)` into the cache while
/// holding its lease, and returns no indices.
pub(super) fn start_receives(
    queue: &mut TransferQueue<RemoteClient>,
    executor: &RemoteExecutor,
    frontier: usize,
    cache_writer: &CacheWriter,
    oid: impl Fn(usize) -> Oid,
    spawned: &mut Spawned<Received>,
) -> Vec<usize> {
    if executor.is_cancelled() {
        return queue
            .cancel(executor)
            .into_iter()
            .map(|(index, _)| index)
            .collect();
    }
    queue.admit(
        executor,
        frontier,
        |_, client| client.download_buffer_bytes(),
        |index, client, lease| {
            let oid = oid(index);
            let cache_writer = cache_writer.clone();
            let executor = executor.clone();
            spawned.spawn(async move {
                let result = {
                    let _lease = lease;
                    receive(&executor, client, cache_writer, oid).await
                };
                (index, result)
            });
        },
    );
    Vec::new()
}

async fn receive(
    executor: &RemoteExecutor,
    client: RemoteClient,
    cache: CacheWriter,
    oid: Oid,
) -> Result<CachePublication, WorkerError> {
    let prepared = match client.prepare_read(oid) {
        gat_io::PreparedObjectRead::File(prepared) => prepared,
        // Box the network state machine once per object, rather than its
        // chunk futures once per chunk. The file path needs neither allocation.
        gat_io::PreparedObjectRead::Network(read) => {
            return Box::pin(receive_network(executor, client, cache, read, oid)).await;
        }
    };
    let cancellation = executor.cancellation();
    let result = executor
        .local_transfer(move || prepared.receive(cache, || cancellation.is_cancelled()))
        .await
        .map_err(WorkerError::from)?
        .map_err(|error| match error {
            gat_io::FileReceiveError::Cancelled => WorkerError::Cancelled,
            gat_io::FileReceiveError::Remote(source) => WorkerError::Remote(source),
            gat_io::FileReceiveError::Cache(source) => WorkerError::Cache(source),
        })?;
    received_result(result)
}

#[allow(
    clippy::large_futures,
    reason = "The entire network state machine is boxed once; inline chunk futures avoid repeated allocations"
)]
async fn receive_network(
    executor: &RemoteExecutor,
    client: RemoteClient,
    cache: CacheWriter,
    read: gat_io::PreparedRemoteRead,
    oid: Oid,
) -> Result<CachePublication, WorkerError> {
    let mut reader = executor
        .cancellable(client.open_read(read))
        .await
        .map_err(|()| WorkerError::Cancelled)?
        .map_err(WorkerError::Remote)?;
    // One chunk buffer moves between the reader and the cache, and is never
    // read into while it is staged. With the reader's retained frame tail,
    // this is all the payload `gat_io::DOWNLOAD_BUFFER_BYTES` reserves.
    let mut body = ReceiveBody::Unstaged(cache);
    let mut next = read_chunk(executor, &mut reader, Vec::new()).await?;
    let tail = loop {
        match next {
            Some(bytes) if bytes.len() == gat_io::TRANSFER_CHUNK_SIZE => {
                // If cancellation refuses admission, the closure and the
                // staged ingest it owns drop here, on a runtime worker:
                // unlinking one temporary file is the only blocking work.
                let (staged, returned) = executor
                    .local_transfer(move || {
                        let staged = body.append(&bytes)?;
                        Ok::<_, CacheError>((staged, bytes))
                    })
                    .await
                    .map_err(WorkerError::from)?
                    .map_err(WorkerError::Cache)?;
                body = staged;
                next = match read_chunk(executor, &mut reader, returned).await {
                    Ok(next) => next,
                    Err(error) => {
                        drop(reader);
                        // Unlinking the staged temporary file blocks, so it
                        // runs on the blocking pool, drained even after
                        // cancellation; it fails only at runtime shutdown.
                        executor.local(move || drop(body)).await.ok();
                        return Err(error);
                    }
                };
            }
            // A short chunk has already consumed EOF. Publish it in the same
            // local task that stages it, without scheduling another read.
            tail => break tail,
        }
    };
    drop(reader);
    publish_received(executor, oid, body, tail).await
}

async fn read_chunk(
    executor: &RemoteExecutor,
    reader: &mut RemoteRead,
    buffer: Vec<u8>,
) -> Result<Option<Vec<u8>>, WorkerError> {
    executor
        .cancellable(reader.next_into(buffer))
        .await
        .map_err(|()| WorkerError::Cancelled)?
        .map_err(WorkerError::Remote)
}

// Keep the completed body owned through cancellation-aware local admission and
// durability work. No remote response remains live at this boundary.
async fn publish_received(
    executor: &RemoteExecutor,
    oid: Oid,
    body: ReceiveBody,
    tail: Option<Vec<u8>>,
) -> Result<CachePublication, WorkerError> {
    let cancellation = executor.cancellation();
    let result = executor
        .local_transfer(move || {
            let body = match tail {
                Some(tail) => body.append(&tail).map_err(WorkerError::Cache)?,
                None => body,
            };
            // Preserve the cancellation boundary between staging the final
            // chunk and starting publication.
            if cancellation.is_cancelled() {
                return Err(WorkerError::Cancelled);
            }
            body.finish(oid).map_err(WorkerError::Cache)
        })
        .await
        .map_err(WorkerError::from)??;
    received_result(result)
}

const fn received_result(result: ExpectedIngest) -> Result<CachePublication, WorkerError> {
    match result {
        ExpectedIngest::Published { publication } => Ok(publication),
        ExpectedIngest::HashMismatch { actual } => Err(WorkerError::HashMismatch { actual }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn received_body_preserves_bytes_across_the_unstaged_to_staged_transition() {
        for size in [
            0,
            gat_io::TRANSFER_CHUNK_SIZE - 1,
            gat_io::TRANSFER_CHUNK_SIZE,
            gat_io::TRANSFER_CHUNK_SIZE + 1,
            3 * gat_io::TRANSFER_CHUNK_SIZE + 17,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cache =
                gat_io::RepositoryLayout::at(dir.path().to_owned()).resolve_cache_root(None);
            let bytes: Vec<u8> = (0..=250).cycle().take(size).collect();
            let oid = Oid::from_bytes(*blake3::hash(&bytes).as_bytes());
            let mut body = ReceiveBody::Unstaged(cache.writer());
            assert!(!cache.display_path().exists());
            for chunk in bytes.chunks(gat_io::TRANSFER_CHUNK_SIZE) {
                body = body.append(chunk).unwrap();
                assert!(matches!(body, ReceiveBody::Staged(_)));
            }
            assert!(matches!(
                body.finish(oid).unwrap(),
                ExpectedIngest::Published { .. }
            ));
            assert_eq!(
                cache.open_client().verify(&oid).unwrap(),
                gat_io::ObjectVerification::Valid
            );
        }
    }

    #[test]
    fn received_body_checks_identity_before_syncing_or_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let cache = gat_io::RepositoryLayout::at(dir.path().to_owned()).resolve_cache_root(None);
        let oid = Oid::from_bytes(*blake3::hash(b"payload").as_bytes());
        let before = gat_io::cache_sync_all_call_count();

        assert!(matches!(
            ReceiveBody::Unstaged(cache.writer())
                .append(b"wrong")
                .unwrap()
                .finish(oid)
                .unwrap(),
            ExpectedIngest::HashMismatch { .. }
        ));
        assert_eq!(gat_io::cache_sync_all_call_count(), before);
        assert!(!cache.presence().contains(&oid));

        assert!(matches!(
            ReceiveBody::Unstaged(cache.writer())
                .append(b"payload")
                .unwrap()
                .finish(oid)
                .unwrap(),
            ExpectedIngest::Published { .. }
        ));
        assert_eq!(gat_io::cache_sync_all_call_count(), before + 1);
        assert!(cache.presence().contains(&oid));
    }

    #[test]
    fn final_short_chunk_is_staged_and_published_by_one_worker() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cache = gat_io::RepositoryLayout::at(dir.path().to_owned()).resolve_cache_root(None);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::tiny().remote);
        let prefix = vec![42; gat_io::TRANSFER_CHUNK_SIZE];
        let tail = b"final bytes";
        // A body that ends within its first chunk is unstaged until then; a
        // longer one has staged its full chunks before the short tail.
        for staged in [false, true] {
            let mut hasher = blake3::Hasher::new();
            let body = if staged {
                hasher.update(&prefix);
                ReceiveBody::Unstaged(cache.writer())
                    .append(&prefix)
                    .unwrap()
            } else {
                ReceiveBody::Unstaged(cache.writer())
            };
            hasher.update(tail);
            let oid = Oid::from_bytes(*hasher.finalize().as_bytes());
            let before = executor.local_submissions();
            runtime
                .block_on(publish_received(&executor, oid, body, Some(tail.to_vec())))
                .unwrap();
            assert_eq!(executor.local_submissions() - before, 1);
            assert_eq!(
                cache.open_client().verify(&oid).unwrap(),
                gat_io::ObjectVerification::Valid
            );
        }
    }

    /// A body of exactly whole chunks has staged all of them when the
    /// reader reports EOF, so publication runs without a tail.
    #[test]
    fn whole_chunks_publish_without_a_tail_in_one_worker() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cache = gat_io::RepositoryLayout::at(dir.path().to_owned()).resolve_cache_root(None);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::tiny().remote);
        let chunk = vec![42; gat_io::TRANSFER_CHUNK_SIZE];
        let mut hasher = blake3::Hasher::new();
        let mut body = ReceiveBody::Unstaged(cache.writer());
        for _ in 0..2 {
            hasher.update(&chunk);
            body = body.append(&chunk).unwrap();
        }
        let oid = Oid::from_bytes(*hasher.finalize().as_bytes());
        let before = executor.local_submissions();
        runtime
            .block_on(publish_received(&executor, oid, body, None))
            .unwrap();
        assert_eq!(executor.local_submissions() - before, 1);
        assert_eq!(
            cache.open_client().verify(&oid).unwrap(),
            gat_io::ObjectVerification::Valid
        );
    }

    #[test]
    fn file_receive_uses_one_worker_and_a_file_specific_reservation() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let client = handles[0].client().clone();
        let tmp = tempfile::tempdir().unwrap();
        let cache = gat_io::RepositoryLayout::at(tmp.path().to_owned()).resolve_cache_root(None);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::tiny().remote);
        assert!(client.download_buffer_bytes() > gat_io::TRANSFER_CHUNK_SIZE);
        assert!(client.download_buffer_bytes() < gat_io::DOWNLOAD_BUFFER_BYTES);
        for size in [
            0,
            7,
            gat_io::TRANSFER_CHUNK_SIZE + 1,
            3 * gat_io::TRANSFER_CHUNK_SIZE + 17,
        ] {
            let bytes: Vec<u8> = (0..=250).cycle().take(size).collect();
            let oid = Oid::from_bytes(*blake3::hash(&bytes).as_bytes());
            client.write(&gat_io::object_key_oid(&oid), bytes).unwrap();
            let before = executor.local_submissions();
            let lease = executor
                .try_transfer(handles[0].id(), client.download_buffer_bytes())
                .unwrap();
            runtime
                .block_on(receive(&executor, client.clone(), cache.writer(), oid))
                .unwrap();
            drop(lease);
            assert_eq!(executor.local_submissions() - before, 1);
            assert_eq!(
                cache.open_client().verify(&oid).unwrap(),
                gat_io::ObjectVerification::Valid
            );
        }
    }

    #[test]
    fn cancelled_publication_discards_tiny_and_streaming_payloads() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            for streaming in [false, true] {
                for queued in [false, true] {
                    let tmp = tempfile::tempdir().unwrap();
                    let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
                    let cache = layout.resolve_cache_root(None);
                    let executor =
                        RemoteExecutor::new(crate::limits::ExecutionLimits::tiny().remote);
                    let bytes = vec![
                        42;
                        if streaming {
                            2 * gat_io::TRANSFER_CHUNK_SIZE
                        } else {
                            17
                        }
                    ];
                    let oid = Oid::from_bytes(*blake3::hash(&bytes).as_bytes());
                    let (body, tail) = if streaming {
                        let body = ReceiveBody::Unstaged(cache.writer())
                            .append(&bytes)
                            .unwrap();
                        assert_eq!(std::fs::read_dir(cache.display_path()).unwrap().count(), 1);
                        (body, None)
                    } else {
                        (ReceiveBody::Unstaged(cache.writer()), Some(bytes))
                    };
                    let (started, running) = tokio::sync::oneshot::channel();
                    let (release, released) = std::sync::mpsc::channel();
                    let blocker = tokio::task::spawn_blocking(move || {
                        started.send(()).unwrap();
                        released.recv().unwrap();
                    });
                    running.await.unwrap();
                    let publication = publish_received(&executor, oid, body, tail);
                    tokio::pin!(publication);
                    if queued {
                        assert!(futures::poll!(&mut publication).is_pending());
                    }
                    executor.cancellation().cancel();
                    if queued {
                        // Cancellation must still drain a task that owns the
                        // ingest, even when the blocking pool has not started it.
                        assert!(futures::poll!(&mut publication).is_pending());
                        if streaming {
                            assert_eq!(std::fs::read_dir(cache.display_path()).unwrap().count(), 1);
                        }
                    }
                    release.send(()).unwrap();
                    blocker.await.unwrap();
                    assert!(matches!(publication.await, Err(WorkerError::Cancelled)));
                    if streaming {
                        assert_eq!(std::fs::read_dir(cache.display_path()).unwrap().count(), 0);
                    } else {
                        assert!(!cache.display_path().exists());
                    }
                    assert_eq!(
                        cache.open_client().verify(&oid).unwrap(),
                        gat_io::ObjectVerification::Missing
                    );
                }
            }
        });
    }

    #[test]
    fn receive_streams_large_file_and_never_publishes_a_mismatch() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let client = handles[0].client().clone();
        let tmp = tempfile::tempdir().unwrap();
        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        let cache = layout.resolve_cache_root(None);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::tiny().remote);
        let bytes = vec![42; 3 * gat_io::TRANSFER_CHUNK_SIZE + 17];
        let oid = Oid::from_bytes(*blake3::hash(&bytes).as_bytes());
        client
            .write(&gat_io::object_key_oid(&oid), bytes.clone())
            .unwrap();
        runtime
            .block_on(receive(&executor, client.clone(), cache.writer(), oid))
            .unwrap();
        let verified = cache.open_client();
        assert_eq!(
            verified.verify(&oid).unwrap(),
            gat_io::ObjectVerification::Valid
        );
        let wrong_oid = Oid::from_bytes(*blake3::hash(b"different").as_bytes());
        client
            .write(&gat_io::object_key_oid(&wrong_oid), bytes)
            .unwrap();
        assert!(
            matches!(runtime.block_on(receive(&executor, client, cache.writer(), wrong_oid)),
            Err(WorkerError::HashMismatch { actual }) if actual == oid)
        );
        assert_eq!(
            verified.verify(&wrong_oid).unwrap(),
            gat_io::ObjectVerification::Missing
        );
    }

    #[test]
    fn cancellation_before_read_does_not_publish_or_open_the_body() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let tmp = tempfile::tempdir().unwrap();
        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        let cache = layout.resolve_cache_root(None);
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::tiny().remote);
        executor.cancellation().cancel();
        // No object exists remotely: opening it would report a remote failure.
        assert!(matches!(
            runtime.block_on(receive(
                &executor,
                handles[0].client().clone(),
                cache.writer(),
                Oid::from_bytes([0; 32])
            )),
            Err(WorkerError::Cancelled)
        ));
        assert!(!cache.display_path().exists());
    }
}
