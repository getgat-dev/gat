//! Root-owned failure mapping for local status and tracked-file listing.

use super::super::super::Failure;
use gat_command::{LsFilesError, StatusError};

impl From<StatusError> for Failure {
    fn from(err: StatusError) -> Self {
        match err {
            StatusError::Policy(source) => source.into(),
            StatusError::Snapshot(source) => source.into(),
            StatusError::Repository(source) => source.into(),
            StatusError::Compare(source) => source.into(),
        }
    }
}

impl From<LsFilesError> for Failure {
    fn from(err: LsFilesError) -> Self {
        match err {
            LsFilesError::Repository(source) => source.into(),
            LsFilesError::DesiredState(source) => source.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::error::map::assert_sentinel_hidden_but_retained;
    use crate::error::{ErrorCode, Failure};

    const SENTINEL: &str = "SENTINEL-status-technical";

    fn io() -> std::io::Error {
        std::io::Error::other(SENTINEL)
    }

    fn state() -> gat_io::StateStoreError {
        gat_io::StateStoreError::InvalidRow {
            detail: SENTINEL.into(),
        }
    }

    #[test]
    fn wrapped_sources_hide_their_technical_text_but_retain_it() {
        use gat_command::StatusError;
        let cases = [
            (
                StatusError::Snapshot(state().into()),
                ErrorCode::StateCorrupt,
            ),
            (
                StatusError::Repository(gat_engine::RepositoryError::CurrentDirectory(io())),
                ErrorCode::FilesystemUnavailable,
            ),
            (
                StatusError::Compare(state().into()),
                ErrorCode::StateCorrupt,
            ),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().code(), expected);
            assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }
    }

    #[test]
    fn ls_files_sources_hide_their_technical_text_but_retain_it() {
        use gat_command::LsFilesError;
        let cases = [
            (
                LsFilesError::Repository(gat_engine::RepositoryError::CurrentDirectory(io())),
                ErrorCode::FilesystemUnavailable,
            ),
            (
                LsFilesError::DesiredState(gat_engine::RepositoryStateError::Read {
                    source: Box::new(state().into()),
                }),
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
