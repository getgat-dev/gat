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
                Self::new(diagnostic)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden;

    #[test]
    fn open_failure_hides_the_secret() {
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
        assert_sentinel_hidden(&failure, SECRET);
    }
}
