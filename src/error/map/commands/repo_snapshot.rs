//! `Failure` mapping for coherent repository-snapshot acquisition.

use super::super::super::{Diagnostic, Failure};
use super::super::repository::{lock_diagnostic, repository_access_diagnostic};
use super::super::{cancelled, config_load_summary, state_diagnostic};
use gat_engine::{
    RepoSnapshotError, RepoSnapshotErrorKind, RepositoryAccessFailureKind, SnapshotFailureKind,
};

impl From<RepoSnapshotError> for Failure {
    fn from(err: RepoSnapshotError) -> Self {
        Self::new(acquisition_diagnostic(err.kind()))
    }
}

pub(in crate::error::map) fn acquisition_diagnostic(kind: &RepoSnapshotErrorKind) -> Diagnostic {
    match kind {
        RepoSnapshotErrorKind::Cancelled => cancelled("Operation cancelled"),
        RepoSnapshotErrorKind::Repository => Diagnostic::new("Could not prepare the repository"),
        RepoSnapshotErrorKind::RepositoryLocked => {
            repository_access_diagnostic(&RepositoryAccessFailureKind::RepositoryLocked)
        }
        RepoSnapshotErrorKind::RepositoryLock(kind) => {
            repository_access_diagnostic(&RepositoryAccessFailureKind::Filesystem(*kind))
        }
        RepoSnapshotErrorKind::MountRecovery(kind) => {
            super::super::mount::recovery_diagnostic(*kind)
        }
        RepoSnapshotErrorKind::MountPending => super::super::mount::pending_diagnostic(),
        RepoSnapshotErrorKind::MountGitIgnore(kind) => {
            super::super::mount::gitignore_diagnostic(kind)
        }
        RepoSnapshotErrorKind::Configuration(scope, kind) => {
            super::super::config::configuration_diagnostic(kind, config_load_summary(*scope))
        }
        RepoSnapshotErrorKind::State(kind) => state_diagnostic(*kind),
        RepoSnapshotErrorKind::Lock(kind) => lock_diagnostic(kind),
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
            SnapshotFailureKind::OverlappingMounts(overlap) => {
                super::super::config::overlapping_mounts(overlap)
            }
            SnapshotFailureKind::RemoteConfiguration => {
                Diagnostic::new("The effective remote configuration is invalid")
            }
            SnapshotFailureKind::PathPolicy => {
                Diagnostic::new("The effective path policy configuration is invalid")
            }
        },
        RepoSnapshotErrorKind::Filesystem(kind) => {
            super::super::filesystem_diagnostic(*kind, "Could not access repository state files")
        }
        RepoSnapshotErrorKind::Conflict => {
            Diagnostic::new("The desired state changed during snapshot acquisition")
                .with_hint(super::super::desired_revision::RERUN_HINT)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden;
    use gat_engine::{
        DesiredRevisionError, LockFailureKind, MountWorkflowError, RepositoryAccessError,
        RepositoryError,
    };
    use gat_io::{AtomicError, StateStoreError};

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
    /// keeps that text out of the rendered diagnostic.
    /// `Cancelled`, `Repository`, and `Snapshot` are omitted: their only
    /// constructible sources carry no dynamic text (or are engine-private).
    #[test]
    fn every_text_carrying_kind_hides_its_source_text() {
        let cases: Vec<(RepoSnapshotError, &str)> = vec![
            (
                AtomicError::LockTimedOut {
                    path: SENTINEL.into(),
                }
                .into(),
                "Another Gat process is modifying this repository",
            ),
            (
                AtomicError::WriteFailed {
                    path: SENTINEL.into(),
                    source: io(std::io::ErrorKind::PermissionDenied),
                }
                .into(),
                "Could not acquire the repository lock",
            ),
            (
                MountWorkflowError::ReadJournal {
                    source: Box::new(io(std::io::ErrorKind::Other)),
                }
                .into(),
                "Could not read the pending mount transaction journal",
            ),
            (
                RepositoryError::ConfigLoad {
                    scope: gat_core::config::ConfigScope::Project,
                    source: Box::new(gat_io::ConfigError::Unreadable {
                        path: "repo/gat.yaml".into(),
                        source: io(std::io::ErrorKind::Other),
                    }),
                }
                .into(),
                "Could not load the project gat.yaml",
            ),
            (
                StateStoreError::InvalidRow {
                    detail: SENTINEL.into(),
                }
                .into(),
                "Gat's local state is corrupted",
            ),
            (
                RepositoryError::CurrentDirectory(io(std::io::ErrorKind::StorageFull)).into(),
                "Could not access repository state files",
            ),
            (
                lock_error(LockFailureKind::Corrupt),
                "gat.lock is corrupted",
            ),
            (
                lock_error(LockFailureKind::RepairRequired),
                "gat.lock was modified while being read",
            ),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().summary(), expected);
            assert_sentinel_hidden(&failure, SENTINEL);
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
            LockFailureKind::Invalid {
                shard: None,
                reason: Box::new(gat_core::lock::LockDomainError::Empty),
            },
            LockFailureKind::Corrupt,
            LockFailureKind::GitDirectoryPath {
                path: "vendor/.git/config".into(),
            },
            LockFailureKind::UnsupportedFileType,
            LockFailureKind::PermissionDenied,
            LockFailureKind::StorageExhausted,
            LockFailureKind::Unavailable,
            LockFailureKind::RepairRequired,
            LockFailureKind::RepositoryLocked,
            LockFailureKind::ReshapeAcrossMounts,
        ] {
            let expected = lock_diagnostic(&kind);
            let failure = Failure::from(lock_error(kind));
            let diagnostic = failure.diagnostic();
            assert_eq!(diagnostic.summary(), expected.summary());
            assert_eq!(diagnostic.detail(), expected.detail());
            assert_eq!(diagnostic.hints(), expected.hints());
            assert_sentinel_hidden(&failure, SENTINEL);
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
