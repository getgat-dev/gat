//! `Failure` mapping for `gat_engine::RemoteCatalogError`, plus the shared
//! wording for remote names that do not resolve to a configured remote.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_engine::RemoteCatalogError;

/// `gat remote add NAME <url>`, kept unbroken so the command stays copyable.
pub(super) fn remote_add_command(name: &str) -> UserLine {
    UserLine::compose([
        UserLine::authored("gat remote add "),
        UserLine::identifier(name),
        UserLine::authored(" <url>"),
    ])
    .unbroken()
}

/// A requested remote name that no configuration scope defines.
pub(super) fn unknown_remote_diagnostic(name: &str) -> Diagnostic {
    Diagnostic::new(
        ErrorCode::RemoteNotFound,
        "No remote is configured with that name",
    )
    .with_subject(UserLine::identifier(name))
    .with_hint(UserLine::compose([
        UserLine::authored("Run `"),
        remote_add_command(name),
        UserLine::authored("` to configure it."),
    ]))
}

/// No remote is configured for the operation, neither by route nor default.
pub(super) fn no_remote_configured_diagnostic() -> Diagnostic {
    Diagnostic::new(ErrorCode::RemoteNotConfigured, "No remote configured").with_hint(
        UserLine::compose([
            UserLine::authored("Run "),
            UserLine::authored("`gat remote add <name> <url>`").unbroken(),
            UserLine::authored(", or choose an already-configured remote with "),
            UserLine::authored("`gat remote default <name>`").unbroken(),
            UserLine::authored("."),
        ]),
    )
}

/// `remotes.default` names a remote that no configuration scope defines.
pub(super) fn unknown_default_remote(name: &str) -> Failure {
    Failure::expected(
        Diagnostic::new(ErrorCode::RemoteNotFound, "Unknown default remote")
            .with_subject(UserLine::identifier(name))
            .with_hint(UserLine::compose([
                UserLine::authored("add it with `"),
                remote_add_command(name),
                UserLine::authored("` or fix remotes.default"),
            ])),
    )
}

impl From<RemoteCatalogError> for Failure {
    fn from(err: RemoteCatalogError) -> Self {
        match err {
            RemoteCatalogError::Identity(source) => source.into(),
            RemoteCatalogError::UnknownOverride(source) => source.into(),
            RemoteCatalogError::UnknownDefault { name } => unknown_default_remote(&name),
            RemoteCatalogError::NoRemoteConfigured => {
                Self::expected(no_remote_configured_diagnostic())
            }
        }
    }
}

impl From<gat_engine::RemoteIdentityError> for Failure {
    fn from(err: gat_engine::RemoteIdentityError) -> Self {
        let summary = match err {
            gat_engine::RemoteIdentityError::ForeignOwner => {
                "Remote or route belongs to another operation"
            }
            gat_engine::RemoteIdentityError::Exhausted => "Operation identity space exhausted",
        };
        Self::with_source(Diagnostic::new(ErrorCode::Internal, summary), err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn foreign_catalog_diagnostic_does_not_render_configured_secrets() {
        use gat_core::{
            config::{RemoteConfig, RemotesConfig},
            name::RemoteName,
        };
        let mut config = RemotesConfig::default();
        let name = RemoteName::from("SYNTHETIC-SECRET");
        config.by_name.insert(
            name.clone(),
            RemoteConfig::from("unsupported://SYNTHETIC-SECRET".to_owned()),
        );
        let owner = gat_engine::RemoteCatalog::from_config(&config).unwrap();
        let foreign = gat_engine::RemoteCatalog::from_config(&config).unwrap();
        let error = foreign
            .remote_name(owner.id_of(&name).unwrap())
            .unwrap_err();
        let failure = Failure::from(gat_engine::RemoteSessionError::Identity(error));
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::Internal);
        assert!(!diagnostic.summary().contains("SYNTHETIC-SECRET"));
        assert!(diagnostic.subject().is_none());
        assert!(!diagnostic.hints().join(" ").contains("SYNTHETIC-SECRET"));
    }
}
