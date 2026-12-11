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
                comparison_diagnostic(super::super::sync::state_diagnostic(*kind)),
                err,
            ),
            CompareErrorKind::Lock(kind) => Self::with_source(
                comparison_diagnostic(super::super::repository::repository_access_diagnostic(
                    gat_engine::RepositoryAccessFailureKind::Lock(*kind),
                )),
                err,
            ),
            CompareErrorKind::DesiredState(kind) => Self::with_source(
                comparison_diagnostic(super::super::sync::classify_kind(kind)),
                err,
            ),
        }
    }
}

fn comparison_diagnostic(cause: Diagnostic) -> Diagnostic {
    cause.with_detail("Could not prepare repository state for comparison.")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Git-side comparison failures produced through the real snapshot reader.
    /// `GitIndex`, `GitObject`, and `InvalidSnapshot` need a corrupt Git
    /// index/object store and are not constructed here.
    #[test]
    fn git_snapshot_failures_classify_and_hide_their_source_text() {
        const SENTINEL: &str = "SENTINEL-compare-root";
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join(SENTINEL);
        std::fs::create_dir_all(&root).unwrap();
        let layout = gat_io::RepositoryLayout::at(root);
        let open: CompareError = gat_io::LockSnapshot::staged(&layout)
            .err()
            .expect("a directory without Git has no staged snapshot")
            .into();
        let failure = Failure::from(open);
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::RepositoryUnavailable
        );
        crate::error::map::assert_sentinel_hidden_but_retained(&failure, SENTINEL);

        let repo = ::test_support::git_repo_with_initial_commit();
        let layout = gat_io::RepositoryLayout::at(repo.path().to_path_buf());
        let revision: CompareError =
            gat_io::LockSnapshot::at_rev(&layout, &"no-such-revision".into())
                .err()
                .expect("an unknown revision does not resolve")
                .into();
        let failure = Failure::from(revision);
        assert_eq!(failure.diagnostic().code(), ErrorCode::InvalidArgumentValue);
        assert_eq!(
            failure.diagnostic().summary(),
            "Could not resolve that revision"
        );
        assert_eq!(failure.diagnostic().subject(), Some("no-such-revision"));
    }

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
