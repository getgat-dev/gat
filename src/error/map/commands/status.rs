//! Root-owned failure mapping for lock comparisons and tracked-file listing.

use super::super::super::Failure;
use gat_command::{ComparisonError, LsFilesError};

impl From<ComparisonError> for Failure {
    fn from(err: ComparisonError) -> Self {
        match err {
            ComparisonError::Policy(source) => source.into(),
            ComparisonError::Snapshot(source) => source.into(),
            ComparisonError::Repository(source) => source.into(),
            ComparisonError::Compare(source) => source.into(),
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
        use gat_command::ComparisonError;
        let cases = [
            (
                ComparisonError::Snapshot(state().into()),
                "Gat's local state is corrupted",
            ),
            (
                ComparisonError::Repository(gat_engine::RepositoryError::CurrentDirectory(io())),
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
