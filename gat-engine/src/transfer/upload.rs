use super::{RemoteCopy, TransferCacheError, diagnostic_remote, remote_context};
use crate::path_policy::EffectivePathPolicy;
use crate::remote_catalog::RemoteCatalog;
use crate::remote_executor::RemoteExecutor;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_io::{CacheObjectOpenError, VerifiedCacheObject};
use gat_io::{RemoteClient, RemoteError, RemoteErrorClass};
use std::sync::Arc;

/// User-relevant classification of a local cache failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadCacheFailureKind {
    PermissionDenied,
    Missing,
    /// The object's size no longer matches the one verified before the upload.
    Changed,
    Unavailable,
}

/// User-relevant classification of a remote upload failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadRemoteFailureKind {
    PermissionDenied,
    Unavailable,
    OperationFailed,
}

/// The step of an upload to a remote that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadPhase {
    /// Preparing the upload or opening its writer.
    Open,
    /// Sending bytes, including an object sent in a single request.
    Write,
    /// Completing a streamed upload.
    Finalize,
}

impl std::fmt::Display for UploadPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Open => "open",
            Self::Write => "write",
            Self::Finalize => "finalize",
        })
    }
}

/// User-relevant classification of a file remote's write failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadWriteFailureKind {
    PermissionDenied,
    OperationFailed,
}

/// Publication status of a failed file upload. Cancellation is pre-publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileUploadFailure {
    Cancelled,
    NotPublished,
    Published,
}

/// Everything an upload can fail with.
#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error(transparent)]
    Identity(crate::RemoteIdentityError),
    #[error("transfer cancelled")]
    Cancelled,
    #[error(
        "could not write the file upload to {} for `{path}`",
        remote_context(.remote_name, .route.as_ref())
    )]
    FileWrite {
        kind: UploadWriteFailureKind,
        state: FileUploadFailure,
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        source: Box<gat_io::FileWriteError>,
    },
    #[error("{primary}")]
    FileCleanup {
        #[source]
        primary: Box<Self>,
        cleanup: Box<gat_io::FileWriteError>,
    },
    #[error("{primary}")]
    Cleanup {
        #[source]
        primary: Box<Self>,
        cleanup: Box<RemoteError>,
    },
    #[error(transparent)]
    Cache(TransferCacheError),
    #[error("could not open the cached object for `{path}`")]
    CacheOpen {
        kind: UploadCacheFailureKind,
        path: GatPath,
        source: CacheObjectOpenError,
    },
    #[error("could not read the cached object for `{path}`")]
    CacheRead {
        kind: UploadCacheFailureKind,
        path: GatPath,
        source: std::io::Error,
    },
    #[error(
        "could not {phase} the upload to {} for `{path}`",
        remote_context(.remote_name, .route.as_ref())
    )]
    RemoteWrite {
        phase: UploadPhase,
        kind: UploadRemoteFailureKind,
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        source: Box<RemoteError>,
    },
    #[error("the upload task for `{path}` did not complete normally")]
    TaskFailed {
        path: GatPath,
        source: tokio::task::JoinError,
    },
}

const fn io_cache_kind(kind: std::io::ErrorKind) -> UploadCacheFailureKind {
    match kind {
        std::io::ErrorKind::PermissionDenied => UploadCacheFailureKind::PermissionDenied,
        std::io::ErrorKind::NotFound => UploadCacheFailureKind::Missing,
        // Only `WorkerError::remote` reports this kind for a cached object.
        std::io::ErrorKind::InvalidData => UploadCacheFailureKind::Changed,
        _ => UploadCacheFailureKind::Unavailable,
    }
}

impl UploadRemoteFailureKind {
    /// An upload creates its object, so a missing location means that the
    /// remote as a whole is unavailable.
    const fn from_remote(source: &RemoteError) -> Self {
        match source.class() {
            RemoteErrorClass::PermissionDenied => Self::PermissionDenied,
            RemoteErrorClass::NotFound | RemoteErrorClass::Unavailable => Self::Unavailable,
            RemoteErrorClass::Failed => Self::OperationFailed,
        }
    }
}

impl UploadWriteFailureKind {
    const fn from_io(kind: std::io::ErrorKind) -> Self {
        match kind {
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            _ => Self::OperationFailed,
        }
    }
}

pub(crate) fn worker_error(
    catalog: &RemoteCatalog,
    policy: &EffectivePathPolicy,
    object: &RemoteCopy,
    source: WorkerError,
) -> UploadError {
    match source {
        WorkerError::Cancelled => UploadError::Cancelled,
        WorkerError::FileWrite(source) => {
            let (remote_name, route) = diagnostic_remote(catalog, policy, &object.remote);
            UploadError::FileWrite {
                kind: UploadWriteFailureKind::from_io(source.source.kind()),
                state: if source.is_published() {
                    FileUploadFailure::Published
                } else if source.phase == gat_io::FileWritePhase::Cancelled {
                    FileUploadFailure::Cancelled
                } else {
                    FileUploadFailure::NotPublished
                },
                remote_name,
                route,
                path: object.representative_path.clone(),
                source: Box::new(source),
            }
        }
        WorkerError::FileCleanup { primary, cleanup } => UploadError::FileCleanup {
            primary: Box::new(worker_error(catalog, policy, object, *primary)),
            cleanup,
        },
        WorkerError::Cleanup { primary, cleanup } => UploadError::Cleanup {
            primary: Box::new(worker_error(catalog, policy, object, *primary)),
            cleanup,
        },
        WorkerError::CacheOpen(source) => UploadError::CacheOpen {
            kind: io_cache_kind(source.io_kind()),
            path: object.representative_path.clone(),
            source,
        },
        WorkerError::CacheRead(source) => UploadError::CacheRead {
            kind: io_cache_kind(source.kind()),
            path: object.representative_path.clone(),
            source,
        },
        WorkerError::Remote { phase, source } => {
            let (remote_name, route) = diagnostic_remote(catalog, policy, &object.remote);
            UploadError::RemoteWrite {
                phase,
                kind: UploadRemoteFailureKind::from_remote(&source),
                remote_name,
                route,
                path: object.representative_path.clone(),
                source: Box::new(source),
            }
        }
        WorkerError::Task(source) => UploadError::TaskFailed {
            path: object.representative_path.clone(),
            source,
        },
    }
}

pub(crate) enum WorkerError {
    Cancelled,
    FileWrite(gat_io::FileWriteError),
    FileCleanup {
        primary: Box<Self>,
        cleanup: Box<gat_io::FileWriteError>,
    },
    Cleanup {
        primary: Box<Self>,
        cleanup: Box<RemoteError>,
    },
    CacheOpen(CacheObjectOpenError),
    CacheRead(std::io::Error),
    Remote {
        phase: UploadPhase,
        source: RemoteError,
    },
    Task(tokio::task::JoinError),
}

impl WorkerError {
    pub(crate) const fn remote(phase: UploadPhase) -> impl FnOnce(RemoteError) -> Self {
        move |source| match source {
            // Only the remote writer can detect this, but the cache is at fault.
            RemoteError::SourceSizeChanged => {
                Self::CacheRead(std::io::Error::new(std::io::ErrorKind::InvalidData, source))
            }
            source => Self::Remote { phase, source },
        }
    }
}

impl From<gat_io::FileUploadError> for WorkerError {
    fn from(error: gat_io::FileUploadError) -> Self {
        match error {
            gat_io::FileUploadError::Cancelled => Self::Cancelled,
            gat_io::FileUploadError::CacheOpen(source) => Self::CacheOpen(source),
            gat_io::FileUploadError::CacheRead { source, cleanup } => {
                let primary = Self::CacheRead(source);
                match cleanup {
                    Some(cleanup) => Self::FileCleanup {
                        primary: Box::new(primary),
                        cleanup: Box::new(cleanup),
                    },
                    None => primary,
                }
            }
            gat_io::FileUploadError::Write(source) => Self::FileWrite(source),
        }
    }
}

enum PreparedWrite {
    File(gat_io::PreparedFileWrite),
    Network(Box<PreparedNetworkWrite>),
}

struct PreparedNetworkWrite {
    oid: Oid,
    client: RemoteClient,
    options: gat_io::PreparedRemoteWrite,
}

impl PreparedWrite {
    fn buffer_bytes(&self) -> usize {
        match self {
            Self::File(write) => write.buffer_bytes(),
            Self::Network(write) => write.options.buffer_bytes(),
        }
    }
}

impl From<crate::remote_executor::LocalTransferError> for WorkerError {
    fn from(error: crate::remote_executor::LocalTransferError) -> Self {
        match error {
            crate::remote_executor::LocalTransferError::Cancelled => Self::Cancelled,
            crate::remote_executor::LocalTransferError::Task(source) => Self::Task(source),
        }
    }
}

/// One fully prepared upload, containing only owned capabilities that can
/// cross the async and blocking-worker boundaries.
pub(crate) struct PreparedUpload {
    source: VerifiedCacheObject,
    prepared: PreparedWrite,
}

impl PreparedUpload {
    pub(crate) fn buffer_bytes(&self) -> usize {
        self.prepared.buffer_bytes()
    }

    /// # Errors
    /// Returns the remote's refusal to prepare the write, such as a payload
    /// beyond its bounded envelope.
    pub(crate) fn new(
        oid: Oid,
        client: &RemoteClient,
        source: VerifiedCacheObject,
    ) -> Result<Self, RemoteError> {
        let size = source.size();
        let prepared =
            match client.prepare_write(&oid, size, RemoteExecutor::transfer_buffer_limit())? {
                gat_io::PreparedObjectWrite::File(write) => PreparedWrite::File(write),
                gat_io::PreparedObjectWrite::Network(options) => {
                    PreparedWrite::Network(Box::new(PreparedNetworkWrite {
                        oid,
                        client: client.clone(),
                        options,
                    }))
                }
            };
        Ok(Self { source, prepared })
    }
}

/// Executes one prepared upload under the operation-wide remote concurrency
/// budget. The executor permit covers the complete logical upload, including
/// cache open/read, remote writer creation, streaming, and finalization.
pub(crate) async fn execute_upload(
    executor: &RemoteExecutor,
    PreparedUpload { source, prepared }: PreparedUpload,
) -> Result<(), WorkerError> {
    if executor.is_cancelled() {
        return Err(WorkerError::Cancelled);
    }
    let PreparedNetworkWrite {
        oid,
        client,
        options,
    } = match prepared {
        PreparedWrite::File(write) => {
            let cancellation = executor.cancellation();
            return executor
                .local_transfer(move || {
                    write
                        .upload(source, || cancellation.is_cancelled())
                        .map_err(WorkerError::from)
                })
                .await
                .map_err(WorkerError::from)?;
        }
        PreparedWrite::Network(write) => *write,
    };
    if options.whole_object() {
        let bytes = executor
            .local_transfer(move || {
                let mut reader = source.open().map_err(WorkerError::CacheOpen)?;
                reader
                    .read_small(gat_io::TRANSFER_CHUNK_SIZE)
                    .map_err(WorkerError::CacheRead)
            })
            .await
            .map_err(WorkerError::from)??;
        return executor
            .cancellable(client.write_object(&oid, bytes, options))
            .await
            .map_err(|()| WorkerError::Cancelled)?
            .map_err(WorkerError::remote(UploadPhase::Write));
    }
    let (mut reader, first) = executor
        .local_transfer(move || {
            let mut reader = source.open()?;
            let first = reader.read_chunk();
            Ok::<_, CacheObjectOpenError>((reader, first))
        })
        .await
        .map_err(WorkerError::from)?
        .map_err(WorkerError::CacheOpen)?;
    if executor.is_cancelled() {
        return Err(WorkerError::Cancelled);
    }
    let mut writer = executor
        .cancellable(client.open_writer(&oid, options))
        .await
        .map_err(|()| WorkerError::Cancelled)?
        .map_err(WorkerError::remote(UploadPhase::Open))?;
    let result = async {
        // A writer-open failure still takes precedence over a first-read
        // failure, and an opened writer still goes through abort on failure.
        let mut bytes = first.map_err(WorkerError::CacheRead)?;
        while !bytes.is_empty() {
            if executor.is_cancelled() {
                return Err(WorkerError::Cancelled);
            }
            let ((), (returned, next)) = RemoteExecutor::overlap_transfer(
                async {
                    executor
                        .cancellable(writer.write(bytes))
                        .await
                        .map_err(|()| WorkerError::Cancelled)?
                        .map_err(WorkerError::remote(UploadPhase::Write))
                },
                async {
                    executor
                        .local_transfer(move || {
                            let bytes = reader.read_chunk().map_err(WorkerError::CacheRead)?;
                            Ok::<_, WorkerError>((reader, bytes))
                        })
                        .await
                        .map_err(WorkerError::from)?
                },
            )
            .await?;
            reader = returned;
            bytes = next;
        }
        executor
            .cancellable(writer.close())
            .await
            .map_err(|()| WorkerError::Cancelled)?
            .map_err(WorkerError::remote(UploadPhase::Finalize))
    }
    .await;
    if let Err(primary) = result {
        // Coordinators drain spawned uploads, so the writer stays owned until
        // cleanup finishes. Only a task aborted while a panic unwinds the
        // coordinator skips `abort`, leaving the remote's partial write to it.
        return match writer.abort().await {
            Ok(()) => Err(primary),
            Err(cleanup) => Err(WorkerError::Cleanup {
                primary: Box::new(primary),
                cleanup: Box::new(cleanup),
            }),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same outage or rejection is classified alike whichever step of
    /// the upload it interrupts.
    #[test]
    fn remote_failures_keep_their_class_in_every_phase() {
        let (_tmp, repo) = crate::transfer::fixtures::repository(&[(
            "origin",
            "s3://bucket?region=fixture".to_owned(),
        )]);
        let operation = crate::acquire_operation_without_desired_state(
            &repo,
            &gat_core::progress::NoopProgress,
        )
        .unwrap();
        let object = RemoteCopy::new(
            Oid::from_bytes([1; 32]),
            GatPath::parse_canonical("data").unwrap(),
            crate::transfer::fixtures::resolved(&operation, "origin"),
        );
        let outage = || RemoteError::ReadinessTimedOut {
            budget: std::time::Duration::ZERO,
        };
        for phase in [UploadPhase::Open, UploadPhase::Write, UploadPhase::Finalize] {
            for (source, expected) in [
                (outage(), UploadRemoteFailureKind::Unavailable),
                (
                    RemoteError::CleanupTimedOut,
                    UploadRemoteFailureKind::OperationFailed,
                ),
            ] {
                let error = worker_error(
                    operation.remotes_catalog(),
                    operation.policy(),
                    &object,
                    WorkerError::remote(phase)(source),
                );
                assert_eq!(
                    error.to_string(),
                    format!("could not {phase} the upload to remote `origin` for `data`")
                );
                assert!(
                    matches!(
                        &error,
                        UploadError::RemoteWrite { phase: at, kind, .. }
                            if *at == phase && *kind == expected
                    ),
                    "{error:?}"
                );
            }
        }
    }

    /// The writer notices a changed source, but the cache is what is wrong.
    #[test]
    fn a_source_of_the_wrong_size_is_reported_as_a_cache_failure() {
        for phase in [UploadPhase::Open, UploadPhase::Write, UploadPhase::Finalize] {
            assert!(matches!(
                WorkerError::remote(phase)(RemoteError::SourceSizeChanged),
                WorkerError::CacheRead(_)
            ));
        }
    }

    #[test]
    fn file_upload_uses_one_worker_and_a_bounded_reservation_at_every_size() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let (_remote, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["origin"]);
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_root =
            gat_io::RepositoryLayout::at(cache_dir.path().to_owned()).resolve_cache_root(None);
        let cache = cache_root.open_client();
        let executor = RemoteExecutor::new(crate::limits::ExecutionLimits::default().remote);
        for size in [
            0,
            7,
            gat_io::TRANSFER_CHUNK_SIZE + 1,
            5 * gat_io::TRANSFER_CHUNK_SIZE + 17,
        ] {
            let (ingested, _) = cache_root
                .writer()
                .ingest(std::io::Cursor::new(vec![42; size]))
                .unwrap();
            cache.verify(&ingested.oid).unwrap();
            let completed = cache
                .prepare_verification(&[ingested.oid])
                .verify()
                .unwrap();
            let source = cache
                .commit_verified_objects(completed)
                .unwrap()
                .pop()
                .unwrap();
            let gat_io::VerifiedCacheEntry::Valid(source) = source else {
                panic!("fixture source must be verified");
            };
            let prepared = PreparedUpload::new(ingested.oid, handles[0].client(), source).unwrap();
            assert_eq!(
                prepared.buffer_bytes(),
                (size + 1).min(gat_io::TRANSFER_CHUNK_SIZE)
            );
            assert!(matches!(&prepared.prepared, PreparedWrite::File(_)));
            let before = executor.local_submissions();
            let lease = executor
                .try_transfer(handles[0].id(), prepared.buffer_bytes())
                .unwrap();
            let result = runtime.block_on(execute_upload(&executor, prepared));
            drop(lease);
            assert!(result.is_ok());
            assert_eq!(executor.local_submissions() - before, 1);
            assert!(
                handles[0]
                    .client()
                    .prepare_file_presence(&ingested.oid)
                    .unwrap()
                    .check()
                    .unwrap()
            );
        }
    }
}
