//! `Failure` mapping for `gat_engine::RemoteSessionError`.

use crate::error::Failure;
use gat_engine::RemoteSessionError;

impl From<RemoteSessionError> for Failure {
    fn from(err: RemoteSessionError) -> Self {
        match &err {
            RemoteSessionError::Identity(source) => (*source).into(),
            RemoteSessionError::Open { source } => {
                let diagnostic =
                    super::remote::remote_open_diagnostic(source.kind(), source.template());
                Self::with_source(diagnostic, err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden;

    #[test]
    fn open_failure_hides_the_secret_but_retains_the_source() {
        const SECRET: &str = "SENTINEL-remote-session-secret";
        let failure = Failure::from(gat_engine::test_support::remote_session_error_for_test(
            &format!("unsupported://host/path?token={SECRET}"),
        ));
        assert_eq!(
            failure.diagnostic().code(),
            crate::error::ErrorCode::RemoteInvalid
        );
        assert!(
            failure
                .diagnostic()
                .subject()
                .is_some_and(|subject| subject.contains("token="))
        );
        assert!(failure.technical_source().is_some());
        assert_sentinel_hidden(&failure, SECRET);
    }
}
