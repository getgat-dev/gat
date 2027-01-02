//! Semantic failures while reading or mutating repository-owned state.

use gat_core::lock::{LockDomainError, LockShardId};
use gat_io::AtomicError;
use gat_io::LockError;

/// Semantic filesystem failure classes needed above the engine boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesystemFailureKind {
    PermissionDenied,
    StorageExhausted,
    Unavailable,
}

/// Semantic local-state failure classes needed by root diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateFailureKind {
    Busy,
    Corrupt,
    Incompatible,
    PermissionDenied,
    StorageExhausted,
    Unavailable,
}

/// Semantic `gat.lock` failure classes needed above the engine boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockFailureKind {
    /// The rows or the header of the lock are not valid.
    Invalid {
        /// The file at fault, if the lock is sharded and only one is.
        shard: Option<LockShardId>,
        reason: Box<LockDomainError>,
    },
    Corrupt,
    /// A repository-relative path from the lock that enters a Git directory.
    GitDirectoryPath {
        path: String,
    },
    UnsupportedFileType,
    PermissionDenied,
    StorageExhausted,
    Unavailable,
    RepairRequired,
    RepositoryLocked,
    /// The lock cannot change its shard layout because `.gat` is on another
    /// filesystem or mount.
    ReshapeAcrossMounts,
}

/// Application-facing category for repository state access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepositoryAccessFailureKind {
    Lock(LockFailureKind),
    Filesystem(FilesystemFailureKind),
    RepositoryLocked,
}

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Repository state access failure with its physical cause kept private.
#[derive(Debug)]
pub struct RepositoryAccessError {
    kind: RepositoryAccessFailureKind,
    source: BoxedSource,
}

impl RepositoryAccessError {
    fn new(
        kind: RepositoryAccessFailureKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            source: Box::new(source),
        }
    }

    #[must_use]
    pub const fn kind(&self) -> &RepositoryAccessFailureKind {
        &self.kind
    }

    pub(crate) fn from_lock(source: LockError) -> Self {
        Self::new(classify_lock(&source), source)
    }

    pub(crate) fn from_atomic(source: AtomicError) -> Self {
        Self::new(classify_atomic(&source).into(), source)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(
        kind: RepositoryAccessFailureKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::new(kind, source)
    }
}

impl std::fmt::Display for RepositoryAccessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let action = match self.kind {
            RepositoryAccessFailureKind::Lock(_) => "access gat.lock",
            RepositoryAccessFailureKind::Filesystem(_)
            | RepositoryAccessFailureKind::RepositoryLocked => {
                "acquire repository mutation authority"
            }
        };
        write!(formatter, "could not {action}")
    }
}

impl std::error::Error for RepositoryAccessError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

impl From<&std::io::Error> for FilesystemFailureKind {
    fn from(source: &std::io::Error) -> Self {
        classify_io(source)
    }
}

pub(crate) fn classify_io(source: &std::io::Error) -> FilesystemFailureKind {
    classify_io_kind(source.kind())
}

pub(crate) const fn classify_io_kind(kind: std::io::ErrorKind) -> FilesystemFailureKind {
    match kind {
        std::io::ErrorKind::PermissionDenied => FilesystemFailureKind::PermissionDenied,
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => {
            FilesystemFailureKind::StorageExhausted
        }
        _ => FilesystemFailureKind::Unavailable,
    }
}

/// Failure class of an atomic write or repository-lock acquisition: never a
/// `gat.lock` content failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AtomicFailureKind {
    Filesystem(FilesystemFailureKind),
    RepositoryLocked,
}

impl From<AtomicFailureKind> for RepositoryAccessFailureKind {
    fn from(kind: AtomicFailureKind) -> Self {
        match kind {
            AtomicFailureKind::Filesystem(kind) => Self::Filesystem(kind),
            AtomicFailureKind::RepositoryLocked => Self::RepositoryLocked,
        }
    }
}

pub(crate) fn classify_atomic(source: &AtomicError) -> AtomicFailureKind {
    match source.io_kind() {
        Some(kind) => AtomicFailureKind::Filesystem(classify_io_kind(kind)),
        None => AtomicFailureKind::RepositoryLocked,
    }
}

/// Classifies an atomic-write failure for callers that report a lock timeout
/// as unavailable storage rather than as contention.
pub(crate) fn classify_atomic_filesystem(source: &AtomicError) -> FilesystemFailureKind {
    source
        .io_kind()
        .map_or(FilesystemFailureKind::Unavailable, classify_io_kind)
}

/// Filesystem failures can surface while checking an object, staging a
/// working file, or publishing a download. Preserve the same classification
/// across all three operations, including the final atomic write.
pub(crate) fn classify_cache_filesystem(source: &gat_io::CacheError) -> FilesystemFailureKind {
    use gat_io::CacheError;
    match source {
        CacheError::DirectoryUnavailable { source, .. }
        | CacheError::TempFileUnavailable { source, .. }
        | CacheError::PathUnreadable { source, .. }
        | CacheError::EntryUnwritable { source, .. }
        | CacheError::EntryUnreadable { source, .. }
        | CacheError::CopyFailed { source, .. }
        | CacheError::LeaseUnavailable { source, .. } => classify_io(source),
        CacheError::Atomic(source) => classify_atomic_filesystem(source),
        CacheError::WorktreeState(source) => match classify_state(source) {
            StateFailureKind::PermissionDenied => FilesystemFailureKind::PermissionDenied,
            StateFailureKind::StorageExhausted => FilesystemFailureKind::StorageExhausted,
            _ => FilesystemFailureKind::Unavailable,
        },
        CacheError::InUse { .. }
        | CacheError::MaterializationFailed { .. }
        | CacheError::FileState(_) => FilesystemFailureKind::Unavailable,
    }
}

pub(crate) fn classify_lock(source: &LockError) -> RepositoryAccessFailureKind {
    RepositoryAccessFailureKind::Lock(classify_lock_kind(source))
}

pub(crate) fn classify_lock_kind(source: &LockError) -> LockFailureKind {
    match source {
        LockError::Domain(reason) => LockFailureKind::Invalid {
            shard: None,
            reason: Box::new(reason.clone()),
        },
        LockError::InvalidShard { shard, source } => LockFailureKind::Invalid {
            shard: (!shard.is_flat()).then_some(*shard),
            reason: Box::new(source.clone()),
        },
        LockError::GitDirectoryPath { path } => {
            LockFailureKind::GitDirectoryPath { path: path.clone() }
        }
        LockError::Persistence(gat_io::PersistenceError::ReshapeAcrossMounts) => {
            LockFailureKind::ReshapeAcrossMounts
        }
        LockError::CorruptShard { .. }
        | LockError::MixedShardTopology { .. }
        | LockError::NonUtf8Path { .. }
        | LockError::Persistence(_) => LockFailureKind::Corrupt,
        LockError::UnsupportedOnDiskKind { .. } => LockFailureKind::UnsupportedFileType,
        LockError::Io { source, .. } => lock_filesystem_kind(classify_io(source)),
        LockError::FileState(_) => LockFailureKind::RepairRequired,
        LockError::Atomic(source) => match classify_atomic(source) {
            AtomicFailureKind::RepositoryLocked => LockFailureKind::RepositoryLocked,
            AtomicFailureKind::Filesystem(kind) => lock_filesystem_kind(kind),
        },
        LockError::RowSource(_) => LockFailureKind::Unavailable,
    }
}

const fn lock_filesystem_kind(kind: FilesystemFailureKind) -> LockFailureKind {
    match kind {
        FilesystemFailureKind::PermissionDenied => LockFailureKind::PermissionDenied,
        FilesystemFailureKind::StorageExhausted => LockFailureKind::StorageExhausted,
        FilesystemFailureKind::Unavailable => LockFailureKind::Unavailable,
    }
}

pub(crate) fn classify_state(source: &gat_io::StateStoreError) -> StateFailureKind {
    use gat_io::{StateSqlErrorKind, StateStoreError};

    let sql = |kind| match kind {
        StateSqlErrorKind::Busy => StateFailureKind::Busy,
        StateSqlErrorKind::Corrupt => StateFailureKind::Corrupt,
        StateSqlErrorKind::PermissionDenied => StateFailureKind::PermissionDenied,
        StateSqlErrorKind::StorageExhausted => StateFailureKind::StorageExhausted,
        StateSqlErrorKind::Unavailable => StateFailureKind::Unavailable,
    };
    match source {
        StateStoreError::OpenFailed { source, .. }
        | StateStoreError::QueryFailed { source, .. } => sql(source.kind()),
        StateStoreError::DirectoryUnavailable { source, .. } => match classify_io(source) {
            FilesystemFailureKind::PermissionDenied => StateFailureKind::PermissionDenied,
            FilesystemFailureKind::StorageExhausted => StateFailureKind::StorageExhausted,
            FilesystemFailureKind::Unavailable => StateFailureKind::Unavailable,
        },
        StateStoreError::WalUnsupported { .. } => StateFailureKind::Unavailable,
        StateStoreError::UnsupportedSchemaVersion { .. } => StateFailureKind::Incompatible,
        StateStoreError::InvalidRow { .. } => StateFailureKind::Corrupt,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn lock_timeout_is_semantic_and_retains_the_physical_source() {
        const SENTINEL: &str = "sentinel-private-sync-lock";
        let error = RepositoryAccessError::from_atomic(AtomicError::LockTimedOut {
            path: PathBuf::from(SENTINEL),
        });

        assert_eq!(*error.kind(), RepositoryAccessFailureKind::RepositoryLocked);
        assert!(!error.to_string().contains(SENTINEL));
        assert!(
            std::iter::successors(Some(&error as &dyn std::error::Error), |source| source
                .source())
            .any(|source| source.to_string().contains(SENTINEL))
        );
    }

    #[test]
    fn a_full_volume_and_an_exhausted_quota_are_the_same_failure() {
        use std::io::ErrorKind::{QuotaExceeded, StorageFull};
        for kind in [StorageFull, QuotaExceeded] {
            assert_eq!(
                classify_io_kind(kind),
                FilesystemFailureKind::StorageExhausted
            );
        }
    }

    #[test]
    fn atomic_failures_are_classified_without_exposing_scratch_paths() {
        const SCRATCH: &str = ".tmp-SENTINEL_SCRATCH_7fa21c9e";
        let generic_io = || std::io::Error::other("boom");
        let permission_io =
            || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied");
        let storage_full_io =
            || std::io::Error::new(std::io::ErrorKind::StorageFull, "storage full");

        let cases = [
            (
                AtomicError::DirectoryUnavailable {
                    path: PathBuf::from("state"),
                    source: generic_io(),
                },
                RepositoryAccessFailureKind::Filesystem(FilesystemFailureKind::Unavailable),
            ),
            (
                AtomicError::TempFileUnavailable {
                    dir: PathBuf::from("state"),
                    source: permission_io(),
                },
                RepositoryAccessFailureKind::Filesystem(FilesystemFailureKind::PermissionDenied),
            ),
            (
                AtomicError::WriteFailed {
                    path: PathBuf::from(SCRATCH),
                    source: generic_io(),
                },
                RepositoryAccessFailureKind::Filesystem(FilesystemFailureKind::Unavailable),
            ),
            (
                AtomicError::SyncFailed {
                    path: PathBuf::from("state"),
                    source: storage_full_io(),
                },
                RepositoryAccessFailureKind::Filesystem(FilesystemFailureKind::StorageExhausted),
            ),
            (
                AtomicError::PublishFailed {
                    path: PathBuf::from("state"),
                    source: storage_full_io(),
                },
                RepositoryAccessFailureKind::Filesystem(FilesystemFailureKind::StorageExhausted),
            ),
            (
                AtomicError::LockFileUnavailable {
                    path: PathBuf::from("sync.lock"),
                    source: permission_io(),
                },
                RepositoryAccessFailureKind::Filesystem(FilesystemFailureKind::PermissionDenied),
            ),
            (
                AtomicError::LockAcquireFailed {
                    path: PathBuf::from("sync.lock"),
                    source: generic_io(),
                },
                RepositoryAccessFailureKind::Filesystem(FilesystemFailureKind::Unavailable),
            ),
            (
                AtomicError::LockTimedOut {
                    path: PathBuf::from("sync.lock"),
                },
                RepositoryAccessFailureKind::RepositoryLocked,
            ),
        ];

        for (source, expected) in cases {
            let error = RepositoryAccessError::from_atomic(source);
            assert_eq!(*error.kind(), expected);
            assert!(!error.to_string().contains(SCRATCH));
        }
    }

    #[test]
    fn atomic_filesystem_classification_reports_lock_timeouts_as_unavailable() {
        assert_eq!(
            classify_atomic_filesystem(&AtomicError::LockTimedOut {
                path: PathBuf::from("sync.lock"),
            }),
            FilesystemFailureKind::Unavailable
        );
        assert_eq!(
            classify_atomic_filesystem(&AtomicError::WriteFailed {
                path: PathBuf::from("gat.yaml"),
                source: std::io::Error::new(std::io::ErrorKind::StorageFull, "full"),
            }),
            FilesystemFailureKind::StorageExhausted
        );
    }

    #[test]
    fn lock_io_classification_does_not_expose_its_path() {
        const SENTINEL: &str = "sentinel-private-lock-shard";
        let error = RepositoryAccessError::from_lock(LockError::Io {
            operation: "read",
            path: PathBuf::from(SENTINEL),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        });

        assert_eq!(
            *error.kind(),
            RepositoryAccessFailureKind::Lock(LockFailureKind::PermissionDenied)
        );
        assert!(!error.to_string().contains(SENTINEL));
        assert!(
            std::iter::successors(Some(&error as &dyn std::error::Error), |source| source
                .source())
            .any(|source| source.to_string().contains(SENTINEL))
        );
    }
}
