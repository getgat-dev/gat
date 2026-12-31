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
            LsFilesError::Snapshot(source) => source.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::error::Failure;
    use crate::error::map::assert_sentinel_hidden;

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
    fn wrapped_sources_hide_their_technical_text() {
        use gat_command::StatusError;
        let cases = [
            (
                StatusError::Snapshot(state().into()),
                "Gat's local state is corrupted",
            ),
            (
                StatusError::Repository(gat_engine::RepositoryError::CurrentDirectory(io())),
                "Gat could not determine the current directory",
            ),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().summary(), expected);
            assert_sentinel_hidden(&failure, SENTINEL);
        }
    }

    #[test]
    fn ls_files_sources_hide_their_technical_text() {
        use gat_command::LsFilesError;
        let cases = [
            (
                LsFilesError::Repository(gat_engine::RepositoryError::CurrentDirectory(io())),
                "Gat could not determine the current directory",
            ),
            (
                LsFilesError::Snapshot(state().into()),
                "Gat's local state is corrupted",
            ),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().summary(), expected);
            assert_sentinel_hidden(&failure, SENTINEL);
        }
    }
}
