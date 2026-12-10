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
