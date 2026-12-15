//! `Failure` mapping for `crate::app`'s app-level policy errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::app::AppError;
use crate::presentation::UserLine;

impl From<AppError> for Failure {
    fn from(err: AppError) -> Self {
        let diagnostic = match err {
            AppError::HistoryRequiresRemote => Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                "History flags require `--remote`",
            )
            .with_detail(UserLine::compose([
                UserLine::authored("Local "),
                UserLine::command("gat status"),
                UserLine::authored(
                    " compares the working lock with the Git index. Use remote status to check objects referenced by Git history.",
                ),
            ]))
            .with_hint(UserLine::compose([
                UserLine::authored("Add "),
                UserLine::command("--remote <name>"),
                UserLine::authored(", or remove the history selection flags."),
            ])),
            AppError::DryRunConflictsWithFetch => Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                "`--dry-run` cannot be combined with `--fetch`",
            )
            .with_hint("`--dry-run` never fetches. Remove one of the two flags."),
            AppError::DryRunConflictsWithRepair => Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                "`--dry-run` cannot be combined with `--repair`",
            )
            .with_hint("`--dry-run` never repairs. Remove one of the two flags."),
        };
        Self::expected(diagnostic)
    }
}
