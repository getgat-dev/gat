//! `Failure` mapping for coherent repository-snapshot acquisition.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use super::super::repository::repository_access_diagnostic;
use super::super::{lock_code, scoped_summary, state_code};
use crate::presentation::UserLine;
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
        RepoSnapshotErrorKind::Configuration(scope, kind) => {
            let summary = match scope {
                Some(scope) => scoped_summary("Could not load the ", scope, " gat.yaml"),
                None => UserLine::authored("Could not load the repository configuration"),
            };
            Failure::with_source(
                super::super::repository::configuration_diagnostic(kind, summary),
                err,
            )
        }
        RepoSnapshotErrorKind::State(kind) => Failure::with_source(
            Diagnostic::new(state_code(kind), "Could not open Gat's local state"),
            err,
        ),
        RepoSnapshotErrorKind::Lock(kind) => Failure::with_source(
            Diagnostic::new(lock_code(kind), "Could not read gat.lock"),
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
    use std::path::PathBuf;

    use super::*;
    use gat_io::AtomicError;
    use gat_io::StateStoreError;

    #[test]
    fn repository_lock_path_is_hidden_while_the_engine_error_is_retained() {
        let marker = "/private/repository/.gat/state/sync.lock";
        let failure: Failure = RepoSnapshotError::from(AtomicError::LockTimedOut {
            path: PathBuf::from(marker),
        })
        .into();
        let diagnostic = failure.diagnostic();

        assert_eq!(diagnostic.code(), ErrorCode::RepositoryLocked);
        assert!(!diagnostic.summary().contains(marker));
        assert!(
            diagnostic
                .detail()
                .is_none_or(|detail| !detail.contains(marker))
        );
        assert!(
            failure
                .technical_source()
                .and_then(|source| source.downcast_ref::<RepoSnapshotError>())
                .is_some()
        );
    }

    #[test]
    fn state_storage_details_are_hidden_but_semantic_classification_survives() {
        let marker = "private-state-row-marker";
        let failure: Failure = RepoSnapshotError::from(StateStoreError::InvalidRow {
            detail: marker.to_string(),
        })
        .into();
        let diagnostic = failure.diagnostic();

        assert_eq!(diagnostic.code(), ErrorCode::StateCorrupt);
        assert!(!diagnostic.summary().contains(marker));
        assert!(
            diagnostic
                .detail()
                .is_none_or(|detail| !detail.contains(marker))
        );
    }
}
