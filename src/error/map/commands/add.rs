//! `Failure` mapping for `gat_command::AddError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::AddError;

impl From<AddError> for Failure {
    fn from(err: AddError) -> Self {
        match err {
            AddError::Snapshot(source) => (*source).into(),
            AddError::AlreadyGitTracked { ref path } => Self::expected(
                Diagnostic::new(ErrorCode::Conflict, "This path is already tracked by Git")
                    .with_subject(UserLine::gat_path(path))
                    .with_hint(UserLine::compose([
                        UserLine::authored("To stop tracking it in Git, run "),
                        UserLine::command("git --literal-pathspecs rm --cached -- <path>"),
                        UserLine::authored(
                            " from the repository root. Replace `<path>` with the repository-relative \
                             path as one shell-quoted argument.",
                        ),
                    ])),
            ),
            AddError::IgnoredByGatignore { ref path } => Self::expected(
                Diagnostic::new(ErrorCode::Conflict, "This path is ignored by .gatignore")
                    .with_subject(UserLine::gat_path(path))
                    .with_hint(
                        "Edit `.gatignore` or pass `--force` to track this path.",
                    ),
            ),
            AddError::MountOwned(source) => source.into(),
            AddError::Path(source) => source.into(),
            AddError::Lexical(source) => source.into(),
            AddError::UnsupportedFileType { ref path } => Self::expected(
                Diagnostic::new(
                    ErrorCode::UnsupportedFileType,
                    "This file type is not supported",
                )
                .with_subject(UserLine::gat_path(path))
                .with_hint("Gat tracks regular files and directories containing regular files."),
            ),
            AddError::NoMatch { ref pattern } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "No files matched",
                )
                .with_subject(UserLine::identifier(pattern.as_str()))
                .with_hint("Check the path shown from the repository root. Quote glob patterns to let Gat expand them."),
            ),
            AddError::Glob(source) => source.into(),
            AddError::Config(source) => (*source).into(),
            AddError::PathPolicy(source) => source.into(),
            AddError::RepositoryState(source) => (*source).into(),
            AddError::RepositoryMutation(source) => {
                let published = source.is_after_publication();
                let failure = Self::from(*source);
                if !published {
                    return failure;
                }
                failure.map_diagnostic(|diagnostic| {
                    diagnostic.with_detail(
                        "The added paths were already published to gat.lock; tracking completed \
                         but metadata cleanup is incomplete.",
                    )
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_failure_reports_completed_tracking_and_preserves_state_classification() {
        let failure: Failure = AddError::RepositoryMutation(Box::new(
            gat_engine::RepositoryMutationError::RecordMaterialized {
                source: Box::new(
                    gat_io::StateStoreError::InvalidRow {
                        detail: "SENTINEL".into(),
                    }
                    .into(),
                ),
            },
        ))
        .into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::StateCorrupt);
        assert!(
            failure
                .diagnostic()
                .detail()
                .unwrap()
                .contains("already published")
        );
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
        assert!(failure.technical_source().is_some());
    }
}
