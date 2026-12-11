//! `Failure` mapping for `gat_command::RemoteStatusError`.

use super::super::super::Failure;
use crate::presentation::UserLine;
use gat_command::RemoteStatusError;

impl From<RemoteStatusError> for Failure {
    fn from(err: RemoteStatusError) -> Self {
        match err {
            RemoteStatusError::Identity(source) => source.into(),
            RemoteStatusError::Repository(source) => (*source).into(),
            RemoteStatusError::Acquisition(source) => (*source).into(),
            RemoteStatusError::DesiredState(source) => source.into(),
            RemoteStatusError::History(source) => source.into(),
            RemoteStatusError::Lock(source) => source.into(),
            RemoteStatusError::RemoteCatalog(source) => source.into(),
            RemoteStatusError::RemoteSession(source) => source.into(),
            RemoteStatusError::UnknownOverride(source) => source.into(),
            RemoteStatusError::MissingRemoteConfig(source) => source.into(),
            RemoteStatusError::Presence(source) => source.into(),
        }
    }
}

impl From<gat_command::MissingRemoteConfigError> for Failure {
    fn from(err: gat_command::MissingRemoteConfigError) -> Self {
        Self::expected(
            super::super::remote_catalog::no_remote_configured_diagnostic()
                .with_subject(UserLine::gat_path(&err.path)),
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::error::map::assert_sentinel_hidden_but_retained;
    use crate::error::{ErrorCode, Failure};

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
    fn wrapped_sources_hide_their_technical_text_but_retain_it() {
        use gat_command::RemoteStatusError;
        let cases = [
            (
                RemoteStatusError::Repository(Box::new(
                    gat_engine::RepositoryError::CurrentDirectory(io()),
                )),
                ErrorCode::FilesystemUnavailable,
            ),
            (
                RemoteStatusError::Acquisition(Box::new(state().into())),
                ErrorCode::StateCorrupt,
            ),
            (
                RemoteStatusError::DesiredState(gat_engine::RepositoryStateError::Open {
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
