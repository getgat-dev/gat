//! `Failure` mapping for `gat_command::OwnershipError`, shared by
//! `add`/`rm`/`mv`'s mount-ownership guard.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::OwnershipError;

impl From<OwnershipError> for Failure {
    fn from(err: OwnershipError) -> Self {
        let (summary, action) = if err.target != err.path && err.target.is_or_under(&err.path) {
            (
                "A mount needs this path to be a directory",
                " to see how to move the mount target.",
            )
        } else {
            (
                "A mount manages this path",
                " to see how to change the mounted files.",
            )
        };
        Self::expected(
            Diagnostic::new(ErrorCode::MountOwnedPath, summary)
                .with_subject(UserLine::gat_path(&err.path))
                .with_detail(UserLine::compose([
                    UserLine::authored("Mount "),
                    UserLine::identifier(err.mount.as_str()).inline(),
                    UserLine::authored(" owns the paths under "),
                    UserLine::gat_path(&err.target).inline(),
                    UserLine::authored("."),
                ]))
                .with_hint(UserLine::run_hint("gat mount update --help", action)),
        )
    }
}
