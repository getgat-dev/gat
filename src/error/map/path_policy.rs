//! `Failure` mapping for `gat-engine` path-policy errors.

use super::super::{Diagnostic, Failure};
use super::remote_catalog::unknown_remote_diagnostic;
use crate::presentation::UserLine;
use gat_engine::{PathPolicyError, UnknownRemoteOverrideError};

impl From<UnknownRemoteOverrideError> for Failure {
    fn from(err: UnknownRemoteOverrideError) -> Self {
        Self::new(unknown_remote_diagnostic(&err.name))
    }
}

pub(super) fn unknown_route_remote_diagnostic(route: &str, remote: &str) -> Diagnostic {
    Diagnostic::new("Unknown remote in route")
        .with_subject(UserLine::identifier(route))
        .with_detail(UserLine::compose([
            UserLine::authored("Unknown remote "),
            UserLine::identifier(remote).inline(),
            UserLine::authored("."),
        ]))
        .with_hint(UserLine::compose([
            UserLine::use_hint(
                "gat remote add <name> <url>",
                " to add the remote. To change the route, run ",
            ),
            UserLine::command("gat route update <name> --remote <remote>"),
            UserLine::authored(" with the flag for its scope, which "),
            UserLine::command("gat route list -o"),
            UserLine::authored(" shows."),
        ]))
}

impl From<PathPolicyError> for Failure {
    fn from(err: PathPolicyError) -> Self {
        match err {
            PathPolicyError::Mounts(overlap) => {
                Self::new(super::config::overlapping_mounts(&overlap))
            }
            PathPolicyError::Routes(conflict) => {
                Self::new(super::repository::route_conflict_diagnostic(
                    conflict.first.as_str(),
                    conflict.second.as_str(),
                ))
            }
            PathPolicyError::Identity(source) => source.into(),
            PathPolicyError::UnknownRouteRemote {
                route_name, remote, ..
            } => Self::new(unknown_route_remote_diagnostic(&route_name, &remote)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden;

    /// The route's path is diagnostic context only: the route name and remote
    /// are rendered, the path never is.
    #[test]
    fn unknown_route_remote_names_route_and_remote_but_not_the_route_path() {
        const SENTINEL: &str = "SENTINEL-route-path";
        let failure = Failure::from(PathPolicyError::UnknownRouteRemote {
            route_name: "assets".to_string(),
            route_path: SENTINEL.to_string(),
            remote: "backup".to_string(),
        });
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.summary(), "Unknown remote in route");
        assert_eq!(diagnostic.subject(), Some("assets"));
        assert!(diagnostic.detail().unwrap().contains("backup"));
        assert_sentinel_hidden(&failure, SENTINEL);
    }
}
