//! `Failure` mapping for `gat_engine::RemoteCatalogError`, plus the shared
//! wording for remote names that do not resolve to a configured remote.

use super::super::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_engine::RemoteCatalogError;

/// A requested remote name that no configuration scope defines.
pub(super) fn unknown_remote_diagnostic(name: &str) -> Diagnostic {
    Diagnostic::new("Unknown remote")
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
        Some(path) => Diagnostic::new("No remote selected for this path")
            .with_subject(UserLine::gat_path(path)),
        None => Diagnostic::new("No remote selected"),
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
    Diagnostic::new("Default remote does not exist")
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
            RemoteCatalogError::UnknownOverride(source) => source.into(),
            RemoteCatalogError::UnknownDefault { name } => {
                Self::new(unknown_default_remote_diagnostic(&name))
            }
            RemoteCatalogError::NoRemoteConfigured => {
                Self::new(no_remote_configured_diagnostic(None))
            }
        }
    }
}
