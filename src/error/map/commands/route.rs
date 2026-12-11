//! `Failure` mapping for `gat_command::RouteError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::RouteError;

impl From<RouteError> for Failure {
    fn from(err: RouteError) -> Self {
        match err {
            RouteError::Scope(source) => source.into(),
            RouteError::UnknownRemote { remote } => Self::expected(
                super::super::remote_catalog::unknown_remote_diagnostic(remote.as_str()),
            ),
            RouteError::ReservedName => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    UserLine::compose([
                        UserLine::authored("Route name `*` is reserved for "),
                        UserLine::authored("`gat route list`").unbroken(),
                        UserLine::authored("'s synthetic default-remote row"),
                    ]),
                )
                .with_hint("Choose a different name."),
            ),
            RouteError::AlreadyExists { name } => Self::expected(
                Diagnostic::new(ErrorCode::InvalidConfig, "That route already exists")
                    .with_subject(UserLine::identifier(name.as_str()))
                    .with_hint(UserLine::compose([
                        UserLine::authored("Run `"),
                        UserLine::with_identifier("gat route update ", name.as_str(), "")
                            .unbroken(),
                        UserLine::authored("` instead."),
                    ])),
            ),
            RouteError::NotFound { name } => Self::expected(
                Diagnostic::new(ErrorCode::InvalidConfig, "No route with that name")
                    .with_subject(UserLine::identifier(name.as_str())),
            ),
            RouteError::Repository(source) => (*source).into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::error::map::assert_sentinel_hidden_but_retained;
    use crate::error::{ErrorCode, Failure};

    const SENTINEL: &str = "SENTINEL-route-technical";

    fn io() -> std::io::Error {
        std::io::Error::other(SENTINEL)
    }

    #[test]
    fn repository_source_hides_its_technical_text_but_retains_it() {
        let failure = Failure::from(gat_command::RouteError::Repository(Box::new(
            gat_engine::RepositoryError::CurrentDirectory(io()),
        )));
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::FilesystemUnavailable
        );
        assert_sentinel_hidden_but_retained(&failure, SENTINEL);
    }

    #[test]
    fn unknown_remote_shares_the_catalog_wording() {
        let failure = Failure::from(gat_command::RouteError::UnknownRemote {
            remote: gat_core::name::RemoteName::from_string("origin".to_string()),
        });
        let expected = super::super::super::remote_catalog::unknown_remote_diagnostic("origin");
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), expected.code());
        assert_eq!(diagnostic.summary(), expected.summary());
        assert_eq!(diagnostic.subject(), Some("origin"));
        assert_eq!(diagnostic.hints(), expected.hints());
    }
}
