//! `Failure` mapping for engine-owned Git history errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_engine::{HistoryError, HistoryErrorKind};

impl From<gat_core::history::ReversedTimeWindow> for Failure {
    fn from(err: gat_core::history::ReversedTimeWindow) -> Self {
        Self::with_source(
            Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                "The history start date must not be later than the end date",
            )
            .with_hint("Use `--since` with a date at or before `--until`."),
            err,
        )
    }
}

pub(super) fn open_repository_diagnostic() -> Diagnostic {
    Diagnostic::new(
        ErrorCode::RepositoryUnavailable,
        "Could not open the Git repository",
    )
}

pub(super) fn unresolved_revision_diagnostic(revision: &str) -> Diagnostic {
    Diagnostic::new(
        ErrorCode::InvalidArgumentValue,
        "Could not resolve that revision",
    )
    .with_subject(UserLine::identifier(revision))
    .with_hint(if revision == "HEAD" {
        "Check that the current branch has at least one commit."
    } else {
        "Check the branch, tag or commit ID and try again."
    })
}

pub(super) fn invalid_lock_snapshot_diagnostic(label: &str) -> Diagnostic {
    Diagnostic::new(
        ErrorCode::ObjectCorrupt,
        "A persisted gat.lock is not valid",
    )
    .with_subject(UserLine::identifier(label))
    .with_hint("This revision's gat.lock was written by an incompatible tool or is corrupt.")
}

impl From<HistoryError> for Failure {
    fn from(err: HistoryError) -> Self {
        match err.kind() {
            HistoryErrorKind::InvalidDate => {
                let diagnostic = Diagnostic::new(ErrorCode::InvalidArgumentValue, "Invalid date")
                    .with_subject(UserLine::identifier(err.subject()))
                    .with_hint("Use a Git date such as `2025-01-30`.");
                Self::with_source(diagnostic, err)
            }
            HistoryErrorKind::OpenRepository => {
                let diagnostic = match err.root() {
                    Some(root) => open_repository_diagnostic().with_subject(UserLine::path(root)),
                    None => open_repository_diagnostic(),
                };
                Self::with_source(diagnostic, err)
            }
            HistoryErrorKind::RevisionResolution => {
                let diagnostic = unresolved_revision_diagnostic(err.subject());
                Self::with_source(diagnostic, err)
            }
            HistoryErrorKind::Traversal | HistoryErrorKind::UnsupportedHashKind => {
                Self::with_source(
                    Diagnostic::new(
                        ErrorCode::GitOperationFailed,
                        "Could not read the repository's commit history",
                    ),
                    err,
                )
            }
            HistoryErrorKind::InvalidLockSnapshot => {
                let diagnostic = invalid_lock_snapshot_diagnostic(err.subject());
                Self::with_source(diagnostic, err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn invalid_date_retains_the_engine_error_as_its_source() {
        let input = "not-a-date-7f86916d";
        let err = gat_engine::parse_cli_date(input).unwrap_err();
        let failure = Failure::from(err);

        assert_eq!(failure.diagnostic().code(), ErrorCode::InvalidArgumentValue);
        assert_eq!(failure.diagnostic().subject(), Some(input));
        assert!(failure.diagnostic().hints()[0].contains("2025-01-30"));
        assert!(gat_engine::parse_cli_date("2025-01-30").is_ok());
        assert!(
            failure
                .technical_source()
                .is_some_and(|source| source.downcast_ref::<HistoryError>().is_some())
        );
    }

    #[test]
    fn repository_open_failure_uses_the_production_history_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = ::test_support::repository(tmp.path());
        let error = repo
            .visit_history_commits::<HistoryError>(
                &gat_core::history::HistorySelection::default(),
                |_| Ok(()),
            )
            .unwrap_err();
        let failure = Failure::from(error);

        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::RepositoryUnavailable
        );
        assert_eq!(
            failure.diagnostic().summary(),
            "Could not open the Git repository"
        );
        assert_eq!(
            failure.diagnostic().subject(),
            Some(tmp.path().to_string_lossy().as_ref())
        );

        let history = failure
            .technical_source()
            .and_then(|source| source.downcast_ref::<HistoryError>())
            .expect("the root boundary must retain the engine history error");
        let io_history = history
            .source()
            .and_then(|source| source.downcast_ref::<gat_io::GitHistoryError>())
            .expect("the engine error must retain the I/O history error");
        assert!(
            io_history
                .source()
                .and_then(|source| source.downcast_ref::<gat_io::GitOpenError>())
                .is_some(),
            "the I/O history error must retain the physical Git open failure"
        );
    }

    /// A ref whose target object is missing fails history traversal; the
    /// ref name the reader quotes in its technical text is not rendered.
    #[test]
    fn traversal_failure_hides_the_dangling_ref_but_retains_it() {
        const SENTINEL: &str = "SENTINEL-history-dangling-ref";
        let tmp = ::test_support::git_repo_with_initial_commit();
        std::fs::write(
            tmp.path().join(".git/refs/heads").join(SENTINEL),
            format!("{}\n", "0123456789".repeat(4)),
        )
        .unwrap();
        let repo = ::test_support::repository(tmp.path());
        let error = repo
            .visit_history_commits::<HistoryError>(
                &gat_core::history::HistorySelection::conservative_default(),
                |_| Ok(()),
            )
            .unwrap_err();
        assert_eq!(error.kind(), HistoryErrorKind::Traversal);
        let failure = Failure::from(error);

        assert_eq!(failure.diagnostic().code(), ErrorCode::GitOperationFailed);
        assert_eq!(
            failure.diagnostic().summary(),
            "Could not read the repository's commit history"
        );
        crate::error::map::assert_sentinel_hidden_but_retained(&failure, SENTINEL);
    }

    /// A historical `gat.lock` blob that is not UTF-8 names the snapshot,
    /// while the decoder's explanation stays technical.
    #[test]
    fn invalid_historical_lock_names_the_snapshot_and_hides_the_decoder_detail() {
        const TECHNICAL: &str = "not valid UTF-8";
        let tmp = ::test_support::git_repo_with_initial_commit();
        let mut lock = format!("{}\n", gat_core::lock::VERSION).into_bytes();
        lock.extend_from_slice("a".repeat(64).as_bytes());
        lock.extend_from_slice(b"\t\xffbad.bin\n");
        tmp.write("gat.lock", lock);
        tmp.commit_all("invalid lock");
        let repo = ::test_support::repository(tmp.path());
        let error = repo
            .visit_history_lock_entries::<Box<dyn std::error::Error + Send + Sync>>(
                &gat_core::history::HistorySelection::conservative_default(),
                |_, _| Ok(()),
            )
            .unwrap_err()
            .downcast::<HistoryError>()
            .expect("an undecodable lock blob is a history failure");
        assert_eq!(error.kind(), HistoryErrorKind::InvalidLockSnapshot);
        let label = error.subject().to_owned();
        assert!(label.starts_with("gat.lock blob "), "{label}");
        let failure = Failure::from(*error);

        assert_eq!(failure.diagnostic().code(), ErrorCode::ObjectCorrupt);
        assert_eq!(
            failure.diagnostic().summary(),
            "A persisted gat.lock is not valid"
        );
        assert_eq!(failure.diagnostic().subject(), Some(label.as_str()));
        crate::error::map::assert_sentinel_hidden_but_retained(&failure, TECHNICAL);
    }
}
