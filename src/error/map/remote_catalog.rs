//! `Failure` mapping for `gat_engine::RemoteCatalogError`, plus the shared
//! wording for remote names that do not resolve to a configured remote.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_engine::RemoteCatalogError;

/// A requested remote name that no configuration scope defines.
pub(super) fn unknown_remote_diagnostic(name: &str) -> Diagnostic {
    Diagnostic::new(ErrorCode::RemoteNotFound, "Unknown remote")
        .with_subject(UserLine::identifier(name))
        .with_hint(UserLine::compose([
            UserLine::run_hint(
                "gat remote list -o",
                " to check names or add a remote with ",
            ),
            UserLine::command("gat remote add <name> <url>"),
            UserLine::authored("."),
        ]))
}

/// Neither routing nor a default selected a destination for this operation.
pub(super) fn no_remote_configured_diagnostic(
    path: Option<&gat_core::lexical_path::GatPath>,
) -> Diagnostic {
    let diagnostic = match path {
        Some(path) => Diagnostic::new(
            ErrorCode::RemoteNotConfigured,
            "No remote selected for this path",
        )
        .with_subject(UserLine::gat_path(path)),
        None => Diagnostic::new(ErrorCode::RemoteNotConfigured, "No remote selected"),
    };
    diagnostic
        .with_hint(UserLine::compose([
            UserLine::run_hint(
                "gat remote list -o",
                " to check names. Add a remote if needed with ",
            ),
            UserLine::command("gat remote add <name> <url>"),
            UserLine::authored("."),
        ]))
        .with_hint(UserLine::compose([
            UserLine::use_hint("--remote <name>", " for this operation or run "),
            UserLine::command("gat remote default <name>"),
            UserLine::authored(" to set a default."),
        ]))
}

/// `remotes.default` names a remote that no configuration scope defines.
pub(super) fn unknown_default_remote_diagnostic(name: &str) -> Diagnostic {
    Diagnostic::new(ErrorCode::RemoteNotFound, "Default remote does not exist")
        .with_subject(UserLine::identifier(name))
        .with_hint(UserLine::compose([
            UserLine::run_hint(
                "gat remote list -o",
                " to check names. In the scope that set the default, run ",
            ),
            UserLine::command("gat remote default <name>"),
            UserLine::authored(" or "),
            UserLine::command("gat remote default --unset"),
            UserLine::authored("."),
        ]))
}

impl From<RemoteCatalogError> for Failure {
    fn from(err: RemoteCatalogError) -> Self {
        match err {
            RemoteCatalogError::Identity(source) => source.into(),
            RemoteCatalogError::UnknownOverride(source) => source.into(),
            RemoteCatalogError::UnknownDefault { name } => {
                Self::expected(unknown_default_remote_diagnostic(&name))
            }
            RemoteCatalogError::NoRemoteConfigured => {
                Self::expected(no_remote_configured_diagnostic(None))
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
