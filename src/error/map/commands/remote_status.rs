//! `Failure` mapping for `gat_command::RemoteStatusError`.

use super::super::super::Failure;
use gat_command::RemoteStatusError;

impl From<RemoteStatusError> for Failure {
    fn from(err: RemoteStatusError) -> Self {
        match err {
            RemoteStatusError::Setup(source) => source.into(),
            RemoteStatusError::Presence(source) => source.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::error::Failure;
    use crate::error::map::assert_sentinel_hidden;

    const SENTINEL: &str = "SENTINEL-remote-status-technical";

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
        use gat_command::RemoteStatusError;
        let cases = [
            (
                RemoteStatusError::from(gat_engine::RepositoryError::CurrentDirectory(io())),
                "Gat could not determine the current directory",
            ),
            (
                RemoteStatusError::from(gat_engine::RepoSnapshotError::from(state())),
                "Gat's local state is corrupted",
            ),
            (
                RemoteStatusError::from(gat_engine::RepositoryStateError::Open {
                    source: Box::new(state().into()),
                }),
                "Gat couldn't open this repository's local state",
            ),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().summary(), expected);
            assert_sentinel_hidden(&failure, SENTINEL);
        }
    }
}
