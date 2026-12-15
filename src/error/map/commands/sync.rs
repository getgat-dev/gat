//! `Failure` mapping for sync command errors.

use crate::error::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;

impl From<gat_command::SyncError> for Failure {
    fn from(err: gat_command::SyncError) -> Self {
        match err {
            gat_command::SyncError::Acquisition(source) => (*source).into(),
            gat_command::SyncError::Repository(source) => (*source).into(),
            gat_command::SyncError::Repo(source) => (*source).into(),
            gat_command::SyncError::DesiredRevision(source) => source.into(),
            gat_command::SyncError::Reconciliation(source) => source.into(),
            gat_command::SyncError::Fetch(source) => (*source).into(),
            gat_command::SyncError::FetchDuringSync { source, outcome } => Self::from(*source)
                .map_diagnostic(|diagnostic| with_sync_result(diagnostic, &outcome)),
        }
    }
}

fn with_sync_result(diagnostic: Diagnostic, outcome: &gat_command::SyncOutcome) -> Diagnostic {
    if diagnostic.code() == ErrorCode::Interrupted {
        return match crate::output::render::interrupted_changes(outcome) {
            Some(changes) => diagnostic.with_detail(UserLine::compose([
                UserLine::authored("Before interruption: "),
                changes,
                UserLine::authored("."),
            ])),
            None => diagnostic,
        };
    }
    let label = match outcome.scope {
        gat_command::SelectionScope::Unrestricted => "Sync result: ",
        gat_command::SelectionScope::Explicit => "Sync result for the selected paths: ",
        gat_command::SelectionScope::Configured => "Sync result for the configured selection: ",
    };
    diagnostic
        .with_detail(UserLine::compose([
            UserLine::authored(label),
            crate::output::render::change_summary(outcome),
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
    fn wrapped_sources_hide_their_technical_text_but_retain_it() {
        use gat_command::SyncError;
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
