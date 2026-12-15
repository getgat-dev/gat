//! `Failure` mapping for sync command errors.

use crate::error::{Diagnostic, ErrorCode, Failure};
use crate::output::sync_summary::{change_summary, confirmed_changes};
use crate::presentation::UserLine;
use gat_command::{SyncChanges, SyncError, SyncOutcome};

impl From<SyncError> for Failure {
    fn from(err: SyncError) -> Self {
        match err {
            SyncError::Acquisition(source) => (*source).into(),
            SyncError::Repository(source) => (*source).into(),
            SyncError::Repo(source) => (*source).into(),
            SyncError::DesiredRevision(source) => source.into(),
            SyncError::Reconciliation(source) => source.into(),
            SyncError::Fetch(source) => (*source).into(),
            SyncError::Partial { source, effects } => Self::from(*source)
                .map_diagnostic(|diagnostic| with_confirmed_changes(diagnostic, &effects)),
            SyncError::FetchDuringSync { source, outcome } => Self::from(*source)
                .map_diagnostic(|diagnostic| with_sync_result(diagnostic, &outcome)),
        }
    }
}

fn with_confirmed_changes(diagnostic: Diagnostic, effects: &SyncChanges) -> Diagnostic {
    let Some(changes) = confirmed_changes(effects) else {
        return diagnostic;
    };
    let label = if diagnostic.code() == ErrorCode::Interrupted {
        "Before interruption: "
    } else {
        "Before failure: "
    };
    diagnostic.with_detail(UserLine::compose([
        UserLine::authored(label),
        changes,
        UserLine::authored("."),
    ]))
}

fn with_sync_result(diagnostic: Diagnostic, outcome: &SyncOutcome) -> Diagnostic {
    if diagnostic.code() == ErrorCode::Interrupted {
        return with_confirmed_changes(diagnostic, &outcome.confirmed_effects());
    }
    let label = match outcome.scope {
        gat_command::SelectionScope::Unrestricted => "Sync result: ",
        gat_command::SelectionScope::Explicit => "Sync result for the selected paths: ",
        gat_command::SelectionScope::Configured => "Sync result for the configured selection: ",
    };
    diagnostic
        .with_detail(UserLine::compose([
            UserLine::authored(label),
            change_summary(outcome),
            UserLine::authored("."),
        ]))
        .with_hint(
            "After resolving the fetch problem, retry the sync from the same directory with the same selection options.",
        )
}

#[cfg(test)]
mod tests {
    use crate::error::map::assert_sentinel_hidden_but_retained;
    use crate::error::{ErrorCode, Failure};
    use gat_command::{SyncChanges, SyncError};

    const SENTINEL: &str = "SENTINEL-sync-technical";

    fn io() -> std::io::Error {
        std::io::Error::other(SENTINEL)
    }

    fn state() -> gat_io::StateStoreError {
        gat_io::StateStoreError::InvalidRow {
            detail: SENTINEL.into(),
        }
    }

    fn lock_access() -> gat_engine::RepositoryAccessError {
        gat_engine::RepositoryAccessError::for_test(
            gat_engine::RepositoryAccessFailureKind::Lock(gat_engine::LockFailureKind::Corrupt),
            io(),
        )
    }

    #[test]
    fn failed_follow_up_keeps_completed_work_and_the_original_failure() {
        let failure = Failure::from(SyncError::Partial {
            source: Box::new(gat_engine::RepositoryError::CurrentDirectory(io()).into()),
            effects: SyncChanges {
                fetched: 2,
                repaired: 1,
                removed: 1,
                gitignore_rules: Some(0),
                ..SyncChanges::default()
            },
        });
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::FilesystemUnavailable
        );
        assert!(failure.diagnostic().detail().unwrap().ends_with(
            "Before failure: removed 1 managed path, updated .gitignore (0 rules), fetched 2 objects, repaired cache content for 1 path."
        ));
        assert_sentinel_hidden_but_retained(&failure, SENTINEL);
    }

    #[test]
    fn cancellation_keeps_confirmed_work_without_retry_advice() {
        let failure = Failure::from(SyncError::Partial {
            source: Box::new(gat_engine::RepositoryError::Cancelled.into()),
            effects: SyncChanges {
                materialized: 1,
                ..SyncChanges::default()
            },
        });
        assert_eq!(failure.diagnostic().code(), ErrorCode::Interrupted);
        assert_eq!(
            failure.diagnostic().detail().as_deref(),
            Some("Before interruption: restored 1 file.")
        );
        assert!(failure.diagnostic().hint_lines().is_empty());
    }

    #[test]
    fn wrapped_sources_hide_their_technical_text_but_retain_it() {
        let cases = [
            (
                SyncError::Acquisition(Box::new(state().into())),
                ErrorCode::StateCorrupt,
            ),
            (
                SyncError::Repository(Box::new(
                    gat_engine::RepositoryError::CurrentDirectory(io()),
                )),
                ErrorCode::FilesystemUnavailable,
            ),
            (
                SyncError::Repo(Box::new(gat_engine::RepoError::Access(lock_access()))),
                ErrorCode::StateCorrupt,
            ),
            (
                SyncError::DesiredRevision(gat_engine::DesiredRevisionError::Access(lock_access())),
                ErrorCode::StateCorrupt,
            ),
            (
                SyncError::Reconciliation(state().into()),
                ErrorCode::StateCorrupt,
            ),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().code(), expected);
            assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }
    }
}
