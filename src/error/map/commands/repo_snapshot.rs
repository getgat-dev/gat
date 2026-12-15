//! `Failure` mapping for coherent repository-snapshot acquisition.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use super::super::repository::repository_access_diagnostic;
use super::super::{CACHE_UNAVAILABLE_SUMMARY, cancelled, config_load_summary, state_diagnostic};
use gat_engine::{
    RepoSnapshotError, RepoSnapshotErrorKind, RepositoryAccessFailureKind, SnapshotFailureKind,
};

impl From<RepoSnapshotError> for Failure {
    fn from(err: RepoSnapshotError) -> Self {
        match acquisition_diagnostic(err.kind()) {
            Some(diagnostic) => Self::with_source(diagnostic, err),
            None => Self::internal(err),
        }
    }
}

/// The diagnostic for an acquisition failure; `None` for an internal one.
fn acquisition_diagnostic(kind: &RepoSnapshotErrorKind) -> Option<Diagnostic> {
    Some(match kind {
        RepoSnapshotErrorKind::Cancelled => cancelled("Operation cancelled"),
        RepoSnapshotErrorKind::Repository => Diagnostic::new(
            ErrorCode::RepositoryUnavailable,
            "Could not prepare the repository",
        ),
        RepoSnapshotErrorKind::RepositoryLocked => {
            repository_access_diagnostic(RepositoryAccessFailureKind::RepositoryLocked)
        }
        RepoSnapshotErrorKind::RepositoryLock(kind) => {
            repository_access_diagnostic(RepositoryAccessFailureKind::Filesystem(*kind))
        }
        RepoSnapshotErrorKind::MountRecovery(kind) => {
            super::super::mount::recovery_diagnostic(*kind)
        }
        RepoSnapshotErrorKind::Configuration(scope, kind) => {
            super::super::config::configuration_diagnostic(kind, config_load_summary(*scope))
        }
        RepoSnapshotErrorKind::State(kind) => state_diagnostic(*kind),
        RepoSnapshotErrorKind::Lock(kind) => {
            repository_access_diagnostic(RepositoryAccessFailureKind::Lock(*kind))
        }
        RepoSnapshotErrorKind::Snapshot(kind) => match kind {
            SnapshotFailureKind::UnknownSelection(name) => {
                super::super::repository::unknown_default_selection_diagnostic(name.as_str())
            }
            SnapshotFailureKind::UnknownDefaultRemote(name) => {
                super::super::remote_catalog::unknown_default_remote_diagnostic(name.as_str())
            }
            SnapshotFailureKind::UnknownRouteRemote { route, remote } => {
                super::super::path_policy::unknown_route_remote_diagnostic(
                    route.as_str(),
                    remote.as_str(),
                )
            }
            SnapshotFailureKind::ConflictingRoutes { first, second } => {
                super::super::repository::route_conflict_diagnostic(first.as_str(), second.as_str())
            }
            SnapshotFailureKind::OverlappingMounts {
                name,
                target,
                other_name,
                other_target,
            } => super::super::config::overlapping_mounts(
                name.as_deref(),
                target,
                other_name,
                other_target,
            ),
            SnapshotFailureKind::RemoteConfiguration => Diagnostic::new(
                ErrorCode::InvalidConfig,
                "The effective remote configuration is invalid",
            ),
            SnapshotFailureKind::PathPolicy => Diagnostic::new(
                ErrorCode::InvalidConfig,
                "The effective path policy configuration is invalid",
            ),
        },
        RepoSnapshotErrorKind::Filesystem(kind) => Diagnostic::new(
            super::super::filesystem_code(*kind),
            "Could not access repository state files",
        ),
        RepoSnapshotErrorKind::Cache => {
            Diagnostic::new(ErrorCode::CacheUnavailable, CACHE_UNAVAILABLE_SUMMARY)
        }
        RepoSnapshotErrorKind::InvalidPath => Diagnostic::new(
            ErrorCode::InvalidPath,
            "Repository state contains an invalid path",
        ),
        RepoSnapshotErrorKind::InvalidArgument => Diagnostic::new(
            ErrorCode::InvalidArgumentValue,
            "Could not resolve the repository selection",
        ),
        RepoSnapshotErrorKind::Conflict => Diagnostic::new(
            ErrorCode::Conflict,
            "The desired state changed during snapshot acquisition",
        )
        .with_hint(super::super::desired_revision::RERUN_HINT),
        RepoSnapshotErrorKind::Internal => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden_but_retained;
    use gat_engine::{
        DesiredRevisionError, LockFailureKind, MountWorkflowError, RepoError,
        RepositoryAccessError, RepositoryError,
    };
    use gat_io::{AtomicError, CacheError, FileStateError, StateStoreError, WorktreePathError};

    const SENTINEL: &str = "SENTINEL-snapshot-technical-7c1e";

    fn io(kind: std::io::ErrorKind) -> std::io::Error {
        std::io::Error::new(kind, SENTINEL)
    }

    fn lock_error(kind: LockFailureKind) -> RepoSnapshotError {
        DesiredRevisionError::Access(RepositoryAccessError::for_test(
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
                        path: "repo/gat.yaml".into(),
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

    /// A local-state failure reads the same as through sync: per-kind wording.
    #[test]
    fn state_failures_share_the_sync_wording() {
        let failure = Failure::from(RepoSnapshotError::from(StateStoreError::InvalidRow {
            detail: SENTINEL.into(),
        }));
        assert_eq!(
            failure.diagnostic().summary(),
            "Gat's local state is corrupted"
        );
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
