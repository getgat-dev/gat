//! `Failure` mapping for `gat_command::RemoteError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use super::super::remote::remote_open_diagnostic;
use crate::presentation::UserLine;
use gat_command::RemoteError;

impl From<RemoteError> for Failure {
    fn from(err: RemoteError) -> Self {
        match err {
            RemoteError::ValidateUrl(ref source) => {
                let diagnostic = remote_open_diagnostic(source.kind(), source.template());
                Self::new(diagnostic)
            }
            RemoteError::DefaultWouldDangle { name, chosen_in } => Self::new(
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    "Removal would leave the default remote undefined",
                )
                .with_subject(UserLine::identifier(name.as_str()))
                .with_hint(super::default_removal_hint(
                    "gat remote default --unset",
                    chosen_in,
                )),
            ),
            RemoteError::Scope(source) => source.into(),
            RemoteError::ReservedName { name } => Self::new(
                Diagnostic::new(ErrorCode::InvalidConfig, "Reserved remote name")
                    .with_subject(UserLine::identifier(name.as_str()))
                    .with_hint("Choose a different name."),
            ),
            RemoteError::UnknownRemote { name } => Self::new(
                super::super::remote_catalog::unknown_remote_diagnostic(name.as_str()),
            ),
            RemoteError::DuplicateRemote { name } => Self::new(
                Diagnostic::new(ErrorCode::InvalidConfig, "Duplicate remote name")
                    .with_subject(UserLine::identifier(name.as_str()))
                    .with_hint(UserLine::use_hint(
                        "gat remote update <name> --url <url>",
                        " to change the existing remote.",
                    )),
            ),
            RemoteError::Repository(source) => (*source).into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::error::{ErrorCode, Failure};
    use gat_core::endpoint::RemoteUrlTemplate;

    #[test]
    fn validation_failure_names_the_redacted_url() {
        let template = RemoteUrlTemplate::from_string(
            "unsupported://host/path?token=SYNTHETIC-SECRET".to_string(),
        );
        let source = ::test_support::repository(std::path::Path::new("unused"))
            .validate_remote_url(&template)
            .unwrap_err();
        let failure: Failure = gat_command::RemoteError::ValidateUrl(source).into();

        assert_eq!(failure.diagnostic().code(), ErrorCode::RemoteInvalid);
        assert!(failure.diagnostic().subject().is_some_and(
            |subject| subject.contains("token=") && !subject.contains("SYNTHETIC-SECRET")
        ));
        assert!(!failure.diagnostic().summary().contains("SYNTHETIC-SECRET"));
    }

    #[test]
    fn invalid_interpolation_remains_an_expected_argument_failure() {
        let template = RemoteUrlTemplate::from_string(
            "file:///tmp?token=SYNTHETIC-SECRET&value=${TOKEN=SECRET}".to_string(),
        );
        let source = ::test_support::repository(std::path::Path::new("unused"))
            .validate_remote_url(&template)
            .unwrap_err();
        let failure: Failure = gat_command::RemoteError::ValidateUrl(source).into();

        assert_eq!(failure.diagnostic().code(), ErrorCode::InvalidArgumentValue);
        assert_eq!(
            failure.diagnostic().summary(),
            "Invalid `${...}` interpolation"
        );
        assert!(!failure.diagnostic().summary().contains("SYNTHETIC-SECRET"));
        assert!(!failure.diagnostic().summary().contains("TOKEN=SECRET"));
    }

    #[test]
    fn validation_failure_hides_the_backend_text() {
        const SECRET: &str = "SYNTHETIC-REMOTE-SECRET";
        let validation = gat_engine::test_support::remote_url_validation_error_for_test(
            "s3://bucket/path?token=<redacted>",
            SECRET,
        );
        let error = gat_command::RemoteError::ValidateUrl(validation);
        let failure: Failure = error.into();

        assert_eq!(failure.diagnostic().code(), ErrorCode::RemoteInvalid);
        assert!(
            failure
                .diagnostic()
                .subject()
                .is_some_and(|subject| subject.contains("token=") && !subject.contains(SECRET))
        );
        assert!(!failure.diagnostic().summary().contains(SECRET));
    }

    #[test]
    fn backend_failure_renders_original_azure_template_and_hides_source() {
        // hygiene-ok: synthetic template for error mapping; no backend is opened.
        let template = "azblob://${CONTAINER}/gat?endpoint=https://${STORAGE_ACCOUNT}.blob.core.windows.net&sas_token=${SAS_TOKEN}&token=literal-secret";
        let validation = gat_engine::test_support::remote_url_validation_error_for_test(
            template,
            "RESOLVED-BACKEND-SECRET",
        );
        assert!(!format!("{validation:?}").contains("literal-secret"));
        assert!(!format!("{validation:?}").contains("RESOLVED-BACKEND-SECRET"));
        let failure: Failure = gat_command::RemoteError::ValidateUrl(validation).into();
        assert_eq!(
            failure.diagnostic().subject(),
            Some(crate::presentation::UserLine::remote_template(&template.into()).as_str())
        );
        assert!(
            !failure
                .diagnostic()
                .summary()
                .contains("RESOLVED-BACKEND-SECRET")
        );
    }
}
