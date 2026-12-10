//! `Failure` mapping for `gat_engine::CompareError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use super::super::history;
use gat_engine::{CompareError, CompareErrorKind};

impl From<CompareError> for Failure {
    fn from(err: CompareError) -> Self {
        match err.kind() {
            CompareErrorKind::Repository => {
                Self::with_source(history::open_repository_diagnostic(), err)
            }
            CompareErrorKind::GitIndex => Self::with_source(
                Diagnostic::new(
                    ErrorCode::GitOperationFailed,
                    "Could not read the git index",
                ),
                err,
            ),
            CompareErrorKind::Revision(revision) => Self::with_source(
                history::unresolved_revision_diagnostic(revision.as_str()),
                err,
            ),
            CompareErrorKind::GitObject => Self::with_source(
                Diagnostic::new(
                    ErrorCode::GitOperationFailed,
                    "Could not read a persisted gat.lock from git",
                ),
                err,
            ),
            CompareErrorKind::InvalidSnapshot { label } => {
                Self::with_source(history::invalid_lock_snapshot_diagnostic(label), err)
            }
            CompareErrorKind::State(kind) => Self::with_source(
                comparison_diagnostic(&gat_engine::SyncErrorKind::State(*kind)),
                err,
            ),
            CompareErrorKind::Lock(kind) => Self::with_source(
                comparison_diagnostic(&gat_engine::SyncErrorKind::Lock(*kind)),
                err,
            ),
            CompareErrorKind::DesiredState(kind) => {
                Self::with_source(comparison_diagnostic(kind), err)
            }
        }
    }
}

fn comparison_diagnostic(kind: &gat_engine::SyncErrorKind) -> Diagnostic {
    super::super::sync::classify_kind(kind)
        .with_detail("Could not prepare repository state for comparison.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_and_lock_causes_survive_comparison_without_private_details() {
        let state: CompareError = gat_io::StateStoreError::InvalidRow {
            detail: "SENTINEL_STATE".into(),
        }
        .into();
        let failure: Failure = state.into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::StateCorrupt);
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
        let lock: CompareError = gat_engine::SyncError::from(gat_io::AtomicError::LockTimedOut {
            path: "SENTINEL_LOCK".into(),
        })
        .into();
        let failure: Failure = lock.into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::RepositoryLocked);
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
        assert!(failure.technical_source().is_some());
    }
}
