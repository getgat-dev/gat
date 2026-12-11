//! `Failure` mapping for `gat-engine` path-policy errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use super::remote_catalog::{remote_add_command, unknown_default_remote};
use crate::presentation::UserLine;
use gat_engine::{PathPolicyError, UnknownRemoteOverrideError};

impl From<UnknownRemoteOverrideError> for Failure {
    fn from(err: UnknownRemoteOverrideError) -> Self {
        Self::expected(
            Diagnostic::new(ErrorCode::RemoteNotFound, "Unknown remote")
                .with_subject(UserLine::identifier(&err.name))
                .with_hint(UserLine::compose([
                    UserLine::authored("add it with `"),
                    remote_add_command(&err.name),
                    UserLine::authored("` or choose a configured remote"),
                ])),
        )
    }
}

impl From<PathPolicyError> for Failure {
    fn from(err: PathPolicyError) -> Self {
        match err {
            PathPolicyError::Config(source) => source.into(),
            PathPolicyError::Identity(source) => source.into(),
            PathPolicyError::UnknownRouteRemote {
                route_name, remote, ..
            } => Self::expected(
                Diagnostic::new(ErrorCode::RemoteNotFound, "Route names an unknown remote")
                    .with_subject(UserLine::identifier(&route_name))
                    .with_hint(UserLine::compose([
                        UserLine::authored("add `"),
                        UserLine::identifier(&remote),
                        UserLine::authored("` with `"),
                        remote_add_command(&remote),
                        UserLine::authored("` or fix the route"),
                    ])),
            ),
            PathPolicyError::UnknownDefault { name } => unknown_default_remote(&name),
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
        assert_eq!(diagnostic.code(), ErrorCode::RemoteNotFound);
        assert_eq!(diagnostic.subject(), Some("assets"));
        assert!(diagnostic.hints()[0].contains("backup"));
        assert_sentinel_hidden(&failure, SENTINEL);
    }
}
