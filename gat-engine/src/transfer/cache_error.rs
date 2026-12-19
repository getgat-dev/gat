//! Local cache operations shared by transfers in both directions.

use crate::repository_access::{FilesystemFailureKind, classify_cache_filesystem};
use gat_core::lexical_path::GatPath;
use gat_io::CacheError;

/// Which operation on the local cache failed, independently of transfer direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferCacheOperation {
    Verify,
    Recover,
    StoreDownload,
}

/// A local transfer failure. The underlying filesystem error, including any
/// physical path, is retained only as a technical source.
///
/// ```compile_fail
/// use gat_engine::TransferCacheError;
/// fn storage_error(error: TransferCacheError) {
///     let _ = error.source;
/// }
/// ```
#[derive(Debug, thiserror::Error)]
#[error("could not access the local cache for `{path}`")]
pub struct TransferCacheError {
    pub operation: TransferCacheOperation,
    pub kind: FilesystemFailureKind,
    pub path: GatPath,
    #[source]
    source: Box<CacheError>,
}

impl TransferCacheError {
    pub(crate) fn new(
        operation: TransferCacheOperation,
        path: GatPath,
        source: CacheError,
    ) -> Self {
        Self {
            operation,
            kind: classify_cache_filesystem(&source),
            path,
            source: Box::new(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn opaque_source_retains_the_underlying_io_failure() {
        let error = TransferCacheError::new(
            TransferCacheOperation::Recover,
            GatPath::parse_canonical("a").unwrap(),
            CacheError::EntryUnwritable {
                path: "private".into(),
                source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "cache sentinel"),
            },
        );
        assert_eq!(error.kind, FilesystemFailureKind::PermissionDenied);
        let retained = error
            .source()
            .unwrap()
            .source()
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .expect("retain the original I/O cause");
        assert_eq!(retained.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(retained.to_string(), "cache sentinel");
    }

    #[test]
    fn direct_and_atomic_writes_preserve_the_io_classification() {
        let source = gat_io::CacheError::Atomic(gat_io::AtomicError::PublishFailed {
            path: std::path::PathBuf::from("PRIVATE_PATH_SENTINEL"),
            source: std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "PRIVATE_IO_SENTINEL",
            ),
        });
        assert_eq!(
            classify_cache_filesystem(&source),
            FilesystemFailureKind::PermissionDenied
        );
        let source = gat_io::CacheError::Atomic(gat_io::AtomicError::LockTimedOut {
            path: std::path::PathBuf::from("PRIVATE_PATH_SENTINEL"),
        });
        assert_eq!(
            classify_cache_filesystem(&source),
            FilesystemFailureKind::Unavailable
        );
        let source = CacheError::EntryUnwritable {
            path: "private".into(),
            source: std::io::ErrorKind::StorageFull.into(),
        };
        assert_eq!(
            classify_cache_filesystem(&source),
            FilesystemFailureKind::StorageExhausted
        );
    }
}
