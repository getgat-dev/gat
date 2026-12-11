//! `Failure` mapping for `gat_command::DiffError`.

use super::super::super::Failure;
use gat_command::DiffError;

impl From<DiffError> for Failure {
    fn from(err: DiffError) -> Self {
        match err {
            DiffError::Policy(source) => source.into(),
            DiffError::Snapshot(source) => source.into(),
            DiffError::Repository(source) => source.into(),
            DiffError::Compare(source) => source.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::error::map::assert_sentinel_hidden_but_retained;
    use crate::error::{ErrorCode, Failure};

    const SENTINEL: &str = "SENTINEL-diff-technical";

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
        use gat_command::DiffError;
        let cases = [
            (DiffError::Snapshot(state().into()), ErrorCode::StateCorrupt),
            (
                DiffError::Repository(gat_engine::RepositoryError::CurrentDirectory(io())),
                ErrorCode::FilesystemUnavailable,
            ),
            (DiffError::Compare(state().into()), ErrorCode::StateCorrupt),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().code(), expected);
            assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }
    }
}
