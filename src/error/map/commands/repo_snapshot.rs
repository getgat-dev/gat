//! `Failure` mapping for coherent repository-snapshot acquisition.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use super::super::repository::repository_access_diagnostic;
use super::super::{config_load_summary, state_code};
use gat_engine::{
    RepoSnapshotError, RepoSnapshotErrorKind, RepositoryAccessFailureKind, SnapshotFailureKind,
};

impl From<RepoSnapshotError> for Failure {
    fn from(err: RepoSnapshotError) -> Self {
        acquisition_failure(err.kind(), err)
    }
}

fn acquisition_failure(kind: RepoSnapshotErrorKind, err: RepoSnapshotError) -> Failure {
    match kind {
        RepoSnapshotErrorKind::Cancelled => Failure::with_source(
            Diagnostic::new(ErrorCode::Interrupted, "Operation cancelled"),
            err,
        ),
        RepoSnapshotErrorKind::Repository => Failure::with_source(
            Diagnostic::new(
                ErrorCode::RepositoryUnavailable,
                "Could not prepare the repository",
            ),
            err,
        ),
        RepoSnapshotErrorKind::RepositoryLocked => Failure::with_source(
            repository_access_diagnostic(RepositoryAccessFailureKind::RepositoryLocked),
            err,
        ),
        RepoSnapshotErrorKind::RepositoryLock(kind) => Failure::with_source(
            repository_access_diagnostic(RepositoryAccessFailureKind::Filesystem(kind)),
            err,
        ),
        RepoSnapshotErrorKind::MountRecovery(kind) => {
            Failure::with_source(super::super::mount::recovery_diagnostic(kind), err)
        }
        RepoSnapshotErrorKind::Configuration(scope, kind) => Failure::with_source(
            super::super::repository::configuration_diagnostic(kind, config_load_summary(scope)),
            err,
        ),
        RepoSnapshotErrorKind::State(kind) => Failure::with_source(
            Diagnostic::new(state_code(kind), "Could not open Gat's local state"),
            err,
        ),
        RepoSnapshotErrorKind::Lock(kind) => Failure::with_source(
            repository_access_diagnostic(RepositoryAccessFailureKind::Lock(kind)),
            err,
        ),
        RepoSnapshotErrorKind::Snapshot(kind) => {
            let summary = match kind {
                SnapshotFailureKind::RemoteConfiguration => {
                    "The effective remote configuration is invalid"
                }
                SnapshotFailureKind::PathPolicy => {
                    "The effective path policy configuration is invalid"
                }
            };
            Failure::with_source(Diagnostic::new(ErrorCode::InvalidConfig, summary), err)
        }
        RepoSnapshotErrorKind::Filesystem(kind) => Failure::with_source(
            Diagnostic::new(
                super::super::filesystem_code(kind),
                "Could not access repository state files",
            ),
            err,
        ),
        RepoSnapshotErrorKind::Cache => Failure::with_source(
            Diagnostic::new(
                ErrorCode::CacheUnavailable,
                "Could not access the local object cache",
            ),
            err,
        ),
        RepoSnapshotErrorKind::InvalidPath => Failure::with_source(
            Diagnostic::new(
                ErrorCode::InvalidPath,
                "Repository state contains an invalid path",
            ),
            err,
        ),
        RepoSnapshotErrorKind::InvalidArgument => Failure::with_source(
            Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                "Could not resolve the repository selection",
            ),
            err,
        ),
        RepoSnapshotErrorKind::Conflict => Failure::with_source(
            Diagnostic::new(
                ErrorCode::Conflict,
                "The desired state changed during snapshot acquisition",
            )
            .with_hint(super::super::desired_revision::RERUN_HINT),
            err,
        ),
        RepoSnapshotErrorKind::Internal => Failure::internal(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden_but_retained;
    use gat_engine::{
        DesiredRevisionError, MountWorkflowError, RepoError, RepositoryAccessError,
        RepositoryAccessLockFailureKind as LockFailureKind, RepositoryError,
    };
    use gat_io::{AtomicError, CacheError, FileStateError, StateStoreError, WorktreePathError};

    const SENTINEL: &str = "SENTINEL-snapshot-technical-7c1e";

    fn io(kind: std::io::ErrorKind) -> std::io::Error {
        std::io::Error::new(kind, SENTINEL)
    }

    fn lock_error(kind: LockFailureKind) -> RepoSnapshotError {
        DesiredRevisionError::Lock(RepositoryAccessError::for_test(
            RepositoryAccessFailureKind::Lock(kind),
            io(std::io::ErrorKind::Other),
        ))
        .into()
    }

    /// Every snapshot kind whose source can carry dynamic technical text
    /// keeps that text out of the rendered diagnostic but retains it.
    /// `Cancelled`, `Repository`, and `Snapshot` are omitted: their only
    /// constructible sources carry no dynamic text (or are engine-private).
    #[test]
    fn every_text_carrying_kind_hides_its_source_text_but_retains_it() {
        let cases: Vec<(RepoSnapshotError, ErrorCode)> = vec![
            (
                AtomicError::LockTimedOut {
                    path: SENTINEL.into(),
                }
                .into(),
                ErrorCode::RepositoryLocked,
            ),
            (
                AtomicError::WriteFailed {
                    path: SENTINEL.into(),
                    source: io(std::io::ErrorKind::PermissionDenied),
                }
                .into(),
                ErrorCode::PermissionDenied,
            ),
            (
                MountWorkflowError::ReadJournal {
                    source: Box::new(io(std::io::ErrorKind::Other)),
                }
                .into(),
                ErrorCode::RepairRequired,
            ),
            (
                RepositoryError::ConfigLoad {
                    scope: gat_core::config::ConfigScope::Project,
                    source: gat_io::ConfigError::Unreadable {
                        path: SENTINEL.into(),
                        source: io(std::io::ErrorKind::Other),
                    },
                }
                .into(),
                ErrorCode::FilesystemUnavailable,
            ),
            (
                StateStoreError::InvalidRow {
                    detail: SENTINEL.into(),
                }
                .into(),
                ErrorCode::StateCorrupt,
            ),
            (
                RepositoryError::CurrentDirectory(io(std::io::ErrorKind::StorageFull)).into(),
                ErrorCode::StorageExhausted,
            ),
            (
                gat_engine::SyncError::from(CacheError::DirectoryUnavailable {
                    path: SENTINEL.into(),
                    source: io(std::io::ErrorKind::Other),
                })
                .into(),
                ErrorCode::CacheUnavailable,
            ),
            (
                gat_engine::SyncError::from(FileStateError::NotRegularFile {
                    path: SENTINEL.into(),
                })
                .into(),
                ErrorCode::InvalidPath,
            ),
            (
                gat_engine::SyncError::from(DesiredRevisionError::Repository(
                    RepoError::RemoteConfig(gat_core::config::ConfigError::InvalidPath {
                        input: SENTINEL.into(),
                        source: Box::new(gat_core::lexical_path::LexicalPathError::NotRelative {
                            input: SENTINEL.into(),
                        }),
                    }),
                ))
                .into(),
                ErrorCode::InvalidArgumentValue,
            ),
            (
                gat_engine::SyncError::from(FileStateError::Observed {
                    path: SENTINEL.into(),
                })
                .into(),
                ErrorCode::Conflict,
            ),
            (
                gat_engine::SyncError::from(WorktreePathError::Internal {
                    detail: SENTINEL.into(),
                })
                .into(),
                ErrorCode::Internal,
            ),
            (
                lock_error(LockFailureKind::Corrupt),
                ErrorCode::StateCorrupt,
            ),
            (
                lock_error(LockFailureKind::RepairRequired),
                ErrorCode::RepairRequired,
            ),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().code(), expected);
            assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }
    }

    /// A lock failure reads the same through snapshot acquisition as through
    /// direct repository access: one per-kind wording, never a bare summary.
    #[test]
    fn lock_failures_share_the_repository_access_wording() {
        for kind in [
            LockFailureKind::Corrupt,
            LockFailureKind::Incompatible,
            LockFailureKind::InvalidPath,
            LockFailureKind::UnsupportedFileType,
            LockFailureKind::PermissionDenied,
            LockFailureKind::StorageExhausted,
            LockFailureKind::Unavailable,
            LockFailureKind::RepairRequired,
            LockFailureKind::RepositoryLocked,
            LockFailureKind::InvalidArgument,
        ] {
            let failure = Failure::from(lock_error(kind));
            let expected = repository_access_diagnostic(RepositoryAccessFailureKind::Lock(kind));
            let diagnostic = failure.diagnostic();
            assert_eq!(diagnostic.code(), expected.code());
            assert_eq!(diagnostic.summary(), expected.summary());
            assert_eq!(diagnostic.detail(), expected.detail());
            assert_eq!(diagnostic.hints(), expected.hints());
            assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }
        let corrupt = Failure::from(lock_error(LockFailureKind::Corrupt));
        assert_eq!(corrupt.diagnostic().summary(), "gat.lock is corrupted");
        assert!(!corrupt.diagnostic().hints().is_empty());
        let repair = Failure::from(lock_error(LockFailureKind::RepairRequired));
        assert!(
            repair.diagnostic().hints()[0].contains("`gat system repair lock`"),
            "{:?}",
            repair.diagnostic().hints()
        );
    }
}
