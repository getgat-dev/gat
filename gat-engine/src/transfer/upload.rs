use super::RemotePresenceObligation;
use super::{cache_io_kind, diagnostic_remote};
use crate::path_policy::EffectivePathPolicy;
use crate::remote_catalog::RemoteCatalog;
use crate::remote_executor::RemoteExecutor;
use crate::remote_session::RemoteSessionError;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_io::{CacheError, CacheObject, CacheObjectOpenError};
use gat_io::{RemoteClient, RemoteError};
use std::error::Error;
use std::sync::Arc;

/// User-relevant classification of a local cache failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadCacheFailureKind {
    PermissionDenied,
    Missing,
    Unavailable,
}

/// User-relevant classification of a remote writer-open failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadRemoteFailureKind {
    PermissionDenied,
    Unavailable,
    OperationFailed,
}

/// User-relevant classification of a remote stream-write failure.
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
#[derive(Debug)]
pub enum UploadError {
    Identity(crate::RemoteIdentityError),
    Cancelled,
    FileWrite {
        kind: UploadWriteFailureKind,
        state: FileUploadFailure,
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        source: Box<gat_io::FileWriteError>,
    },
    FileCleanup {
        primary: Box<Self>,
        cleanup: Box<gat_io::FileWriteError>,
    },
    Cleanup {
        primary: Box<Self>,
        cleanup: Box<RemoteError>,
    },
    CacheVerification {
        kind: UploadCacheFailureKind,
        path: GatPath,
        source: super::TransferCacheSource,
    },
    CacheOpen {
        kind: UploadCacheFailureKind,
        path: GatPath,
        source: CacheObjectOpenError,
    },
    CacheRead {
        kind: UploadCacheFailureKind,
        path: GatPath,
        source: std::io::Error,
    },
    RemoteOpen {
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        source: Box<RemoteSessionError>,
    },
    WriterOpen {
        kind: UploadRemoteFailureKind,
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        source: Box<RemoteError>,
    },
    WriterWrite {
        kind: UploadWriteFailureKind,
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        source: std::io::Error,
    },
    WriterFinalize {
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        source: std::io::Error,
    },
    TaskFailed {
        path: GatPath,
        source: tokio::task::JoinError,
    },
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Identity(source) => std::fmt::Display::fmt(source, f),
            Self::Cancelled => f.write_str("transfer cancelled"),
            Self::Cleanup { primary, .. } | Self::FileCleanup { primary, .. } => primary.fmt(f),
            Self::FileWrite {
                remote_name,
                route,
                path,
                ..
            } => {
                f.write_str("could not write the file upload to ")?;
                super::write_remote_context(f, remote_name, route.as_ref())?;
                write!(f, " for `{path}`")
            }
            Self::CacheVerification { path, .. } => {
                write!(f, "could not verify the cached object for `{path}`")
            }
            Self::CacheOpen { path, .. } => {
                write!(f, "could not open the cached object for `{path}`")
            }
            Self::CacheRead { path, .. } => {
                write!(f, "could not read the cached object for `{path}`")
            }
            Self::RemoteOpen {
                remote_name,
                route,
                path,
                ..
            } => {
                f.write_str("could not resolve/open ")?;
                super::write_remote_context(f, remote_name, route.as_ref())?;
                write!(f, " for `{path}`")
            }
            Self::WriterOpen {
                remote_name,
                route,
                path,
                ..
            } => {
                f.write_str("could not open an upload to ")?;
                super::write_remote_context(f, remote_name, route.as_ref())?;
                write!(f, " for `{path}`")
            }
            Self::WriterWrite {
                remote_name,
                route,
                path,
                ..
            } => {
                f.write_str("could not write the upload to ")?;
                super::write_remote_context(f, remote_name, route.as_ref())?;
                write!(f, " for `{path}`")
            }
            Self::WriterFinalize {
                remote_name,
                route,
                path,
                ..
            } => {
                f.write_str("could not finalize the upload to ")?;
                super::write_remote_context(f, remote_name, route.as_ref())?;
                write!(f, " for `{path}`")
            }
            Self::TaskFailed { path, .. } => {
                write!(f, "the upload task for `{path}` did not complete normally")
            }
        }
    }
}

impl Error for UploadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Identity(source) => Some(source),
            Self::Cancelled => None,
            Self::Cleanup { primary, .. } | Self::FileCleanup { primary, .. } => {
                Some(primary.as_ref())
            }
            Self::FileWrite { source, .. } => Some(source.as_ref()),
            Self::CacheVerification { source, .. } => Some(source),
            Self::CacheOpen { source, .. } => Some(source),
            Self::CacheRead { source, .. }
            | Self::WriterWrite { source, .. }
            | Self::WriterFinalize { source, .. } => Some(source),
            Self::RemoteOpen { source, .. } => Some(source.as_ref()),
            Self::WriterOpen { source, .. } => Some(source.as_ref()),
            Self::TaskFailed { source, .. } => Some(source),
        }
    }
}

pub(crate) fn cache_error_kind(source: &CacheError) -> UploadCacheFailureKind {
    cache_io_kind(source).map_or(UploadCacheFailureKind::Unavailable, io_cache_kind)
}

const fn io_cache_kind(kind: std::io::ErrorKind) -> UploadCacheFailureKind {
    match kind {
        std::io::ErrorKind::PermissionDenied => UploadCacheFailureKind::PermissionDenied,
        std::io::ErrorKind::NotFound => UploadCacheFailureKind::Missing,
        _ => UploadCacheFailureKind::Unavailable,
    }
}

const fn remote_kind(source: &RemoteError) -> UploadRemoteFailureKind {
    match source {
        RemoteError::PermissionDenied { .. } => UploadRemoteFailureKind::PermissionDenied,
        RemoteError::Unavailable { .. }
        | RemoteError::ReadinessTimedOut { .. }
        | RemoteError::NotFound { .. } => UploadRemoteFailureKind::Unavailable,
        RemoteError::MalformedUrl { .. }
        | RemoteError::UnsupportedScheme { .. }
        | RemoteError::InvalidFileRemote { .. }
        | RemoteError::FileOnlyOption
        | RemoteError::DisallowedScheme
        | RemoteError::UnsupportedCapability { .. }
        | RemoteError::PayloadLimitExceeded { .. }
        | RemoteError::CleanupTimedOut
        | RemoteError::OperationFailed { .. } => UploadRemoteFailureKind::OperationFailed,
    }
}

pub(crate) fn worker_error(
    catalog: &RemoteCatalog,
    policy: &EffectivePathPolicy,
    object: &impl RemotePresenceObligation,
    source: WorkerError,
) -> UploadError {
    match source {
        WorkerError::Cancelled => UploadError::Cancelled,
        WorkerError::FileWrite(source) => {
            let (remote_name, route) = diagnostic_remote(catalog, policy, object.resolved_remote());
            UploadError::FileWrite {
                kind: if source.source.kind() == std::io::ErrorKind::PermissionDenied {
                    UploadWriteFailureKind::PermissionDenied
                } else {
                    UploadWriteFailureKind::OperationFailed
                },
                state: if source.is_published() {
                    FileUploadFailure::Published
                } else if source.phase == gat_io::FileWritePhase::Cancelled {
                    FileUploadFailure::Cancelled
                } else {
                    FileUploadFailure::NotPublished
                },
                remote_name,
                route,
                path: object.representative_path().clone(),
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
            path: object.representative_path().clone(),
            source,
        },
        WorkerError::CacheRead(source) => UploadError::CacheRead {
            kind: io_cache_kind(source.kind()),
            path: object.representative_path().clone(),
            source,
        },
        WorkerError::WriterOpen(source) => {
            let kind = remote_kind(&source);
            let (remote_name, route) = diagnostic_remote(catalog, policy, object.resolved_remote());
            UploadError::WriterOpen {
                kind,
                remote_name,
                route,
                path: object.representative_path().clone(),
                source: Box::new(source),
            }
        }
        WorkerError::WriterWrite(source) => {
            let kind = if source.kind() == std::io::ErrorKind::PermissionDenied {
                UploadWriteFailureKind::PermissionDenied
            } else {
                UploadWriteFailureKind::OperationFailed
            };
            let (remote_name, route) = diagnostic_remote(catalog, policy, object.resolved_remote());
            UploadError::WriterWrite {
                kind,
                remote_name,
                route,
                path: object.representative_path().clone(),
                source,
            }
        }
        WorkerError::WriterFinalize(source) => {
            let (remote_name, route) = diagnostic_remote(catalog, policy, object.resolved_remote());
            UploadError::WriterFinalize {
                remote_name,
                route,
                path: object.representative_path().clone(),
                source,
            }
        }
        WorkerError::Task(source) => UploadError::TaskFailed {
            path: object.representative_path().clone(),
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
    WriterOpen(RemoteError),
    WriterWrite(std::io::Error),
    WriterFinalize(std::io::Error),
    Task(tokio::task::JoinError),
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
    source: CacheObject,
    result_index: usize,
    prepared: Result<PreparedWrite, RemoteError>,
}

impl PreparedUpload {
    pub(crate) fn buffer_bytes(&self) -> usize {
        self.prepared
            .as_ref()
            .map_or(0, PreparedWrite::buffer_bytes)
    }

    #[cfg(test)]
    pub(crate) const fn index(&self) -> usize {
        self.result_index
    }

    pub(crate) fn new(
        oid: Oid,
        client: &RemoteClient,
        source: gat_io::VerifiedCacheObject,
        result_index: usize,
    ) -> Self {
        let size = source.size();
        let prepared = client
            .prepare_write(&oid, size, RemoteExecutor::transfer_buffer_limit())
            .map(|write| match write {
                gat_io::PreparedObjectWrite::File(write) => PreparedWrite::File(write),
                gat_io::PreparedObjectWrite::Network(options) => {
                    PreparedWrite::Network(Box::new(PreparedNetworkWrite {
                        oid,
                        client: client.clone(),
                        options,
                    }))
                }
            });
        Self {
            source: source.into_object(),
            result_index,
            prepared,
        }
    }
}

pub(crate) struct ExecutedUpload {
    pub(crate) result_index: usize,
    pub(crate) result: Result<(), WorkerError>,
}

/// Executes one prepared upload under the operation-wide remote concurrency
/// budget. The executor permit covers the complete logical upload, including
/// cache open/read, remote writer creation, streaming, and finalization.
pub(crate) async fn execute_upload(
    executor: &RemoteExecutor,
    upload: PreparedUpload,
) -> ExecutedUpload {
    let PreparedUpload {
        source,
        result_index,
        prepared,
    } = upload;
    let result = match prepared {
        Ok(prepared) => upload_bytes(executor, source, prepared).await,
        Err(error) => Err(WorkerError::WriterOpen(error)),
    };
    ExecutedUpload {
        result_index,
        result,
    }
}

async fn upload_bytes(
    executor: &RemoteExecutor,
    source: CacheObject,
    prepared: PreparedWrite,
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
            .map_err(WorkerError::WriterOpen);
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
    let expected_size = reader.size();
    let mut writer = executor
        .cancellable(client.open_writer(&oid, options))
        .await
        .map_err(|()| WorkerError::Cancelled)?
        .map_err(WorkerError::WriterOpen)?;
    let result = async {
        let mut sent = 0u64;
        // A writer-open failure still takes precedence over a first-read
        // failure, and an opened writer still goes through abort on failure.
        let mut bytes = first.map_err(WorkerError::CacheRead)?;
        while !bytes.is_empty() {
            if executor.is_cancelled() {
                return Err(WorkerError::Cancelled);
            }
            sent += bytes.len() as u64;
            if sent > expected_size {
                return Err(WorkerError::CacheRead(std::io::Error::other(
                    "cache source changed after verification",
                )));
            }
            let ((), (returned, next)) = RemoteExecutor::overlap_transfer(
                async {
                    executor
                        .cancellable(writer.write(bytes))
                        .await
                        .map_err(|()| WorkerError::Cancelled)?
                        .map_err(|error| WorkerError::WriterWrite(remote_io(error)))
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
        if sent != expected_size {
            return Err(WorkerError::CacheRead(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "cache source changed after verification",
            )));
        }
        executor
            .cancellable(writer.close())
            .await
            .map_err(|()| WorkerError::Cancelled)?
            .map_err(|error| WorkerError::WriterFinalize(remote_io(error)))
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

fn remote_io(error: RemoteError) -> std::io::Error {
    let kind = match &error {
        RemoteError::PermissionDenied { .. } => std::io::ErrorKind::PermissionDenied,
        _ => std::io::ErrorKind::Other,
    };
    std::io::Error::new(kind, error)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let prepared = PreparedUpload::new(ingested.oid, handles[0].client(), source, 0);
            assert_eq!(
                prepared.buffer_bytes(),
                (size + 1).min(gat_io::TRANSFER_CHUNK_SIZE)
            );
            assert!(matches!(&prepared.prepared, Ok(PreparedWrite::File(_))));
            let before = executor.local_submissions();
            let lease = executor
                .try_transfer(handles[0].id(), prepared.buffer_bytes())
                .unwrap();
            let result = runtime.block_on(execute_upload(&executor, prepared));
            drop(lease);
            assert!(result.result.is_ok());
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
