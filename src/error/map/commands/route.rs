//! `Failure` mapping for `gat_command::RouteError`.

use super::super::super::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_command::RouteError;

impl From<RouteError> for Failure {
    fn from(err: RouteError) -> Self {
        match err {
            RouteError::Scope(source) => source.into(),
            RouteError::UnknownRemote { remote } => Self::new(
                super::super::remote_catalog::unknown_remote_diagnostic(remote.as_str()),
            ),
            RouteError::ReservedName => Self::new(
                Diagnostic::new("Reserved route name")
                    .with_subject("*")
                    .with_detail("Gat uses `*` for the default remote.")
                    .with_hint("Choose a different name."),
            ),
            RouteError::AlreadyExists { name } => Self::new(
                Diagnostic::new("Duplicate route name")
                    .with_subject(UserLine::identifier(name.as_str()))
                    .with_hint(UserLine::compose([
                        UserLine::use_hint(
                            "gat route update <name> --path <path>",
                            " to change the path or supply ",
                        ),
                        UserLine::command("--remote <remote>"),
                        UserLine::authored(" to change the destination."),
                    ])),
            ),
            RouteError::NotFound { name } => Self::new(
                Diagnostic::new("Unknown route")
                    .with_subject(UserLine::identifier(name.as_str()))
                    .with_hint(UserLine::run_hint("gat route list -o", " to check names.")),
            ),
            RouteError::Repository(source) => (*source).into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::error::Failure;
    use crate::error::map::assert_sentinel_hidden;

    const SENTINEL: &str = "SENTINEL-route-technical";

    fn io() -> std::io::Error {
        std::io::Error::other(SENTINEL)
    }

    #[test]
    fn repository_source_hides_its_technical_text() {
        let failure = Failure::from(gat_command::RouteError::Repository(Box::new(
            gat_engine::RepositoryError::CurrentDirectory(io()),
        )));
        assert_eq!(
            failure.diagnostic().summary(),
            "Gat could not determine the current directory"
        );
        assert_sentinel_hidden(&failure, SENTINEL);
    }

    #[test]
    fn unknown_remote_shares_the_catalog_wording() {
        let failure = Failure::from(gat_command::RouteError::UnknownRemote {
            remote: gat_core::name::RemoteName::from_string("origin".to_string()),
        });
        let expected = super::super::super::remote_catalog::unknown_remote_diagnostic("origin");
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.summary(), expected.summary());
        assert_eq!(diagnostic.subject(), Some("origin"));
        assert_eq!(diagnostic.hints(), expected.hints());
    }
}
