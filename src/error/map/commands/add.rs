//! `Failure` mapping for `gat_command::AddError`.

use super::super::super::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_command::AddError;
use gat_engine::LockOutcome;

impl From<AddError> for Failure {
    fn from(err: AddError) -> Self {
        match err {
            AddError::Snapshot(source) => (*source).into(),
            AddError::AlreadyGitTracked { ref path } => Self::new(Diagnostic::new("This path is already tracked by Git")
                    .with_subject(UserLine::gat_path(path))
                    .with_hint(UserLine::compose([
                        UserLine::authored("To stop tracking it in Git, run "),
                        UserLine::command("git --literal-pathspecs rm --cached -- <path>"),
                        UserLine::authored(
                            " from the repository root. Replace `<path>` with the repository-relative \
                             path as one shell-quoted argument.",
                        ),
                    ]))),
            AddError::IgnoredByGatignore { ref path } => Self::new(Diagnostic::new("This path is ignored by .gatignore")
                    .with_subject(UserLine::gat_path(path))
                    .with_hint(
                        "Edit `.gatignore` or pass `--force` to track this path.",
                    )),
            AddError::MountOwned(source) => source.into(),
            AddError::Path(source) => source.into(),
            AddError::Lexical(source) => source.into(),
            AddError::UnsupportedFileType { ref path } => Self::new(Diagnostic::new(
                    "This file type is not supported",
                )
                .with_subject(UserLine::gat_path(path))
                .with_hint("Gat tracks regular files and directories containing regular files.")),
            AddError::NoMatch { ref pattern } => Self::new(Diagnostic::new(
                    "No files matched",
                )
                .with_subject(UserLine::identifier(pattern.as_str()))
                .with_hint("Check the path shown from the repository root. Quote glob patterns to let Gat expand them.")),
            AddError::Glob(source) => source.into(),
            AddError::PathPolicy(source) => source.into(),
            AddError::RepositoryState(source) => (*source).into(),
            AddError::RepositoryMutation(source) => {
                let lock = source.lock_outcome();
                let failure = Self::from(*source);
                match lock {
                    LockOutcome::Unchanged => failure,
                    LockOutcome::Uncertain => failure.map_diagnostic(|diagnostic| {
                        diagnostic
                            .without_hints()
                            .with_detail("gat.lock may track only some of the added paths.")
                            .with_hint(UserLine::compose([
                                UserLine::authored("Repeat the same "),
                                UserLine::command("gat add"),
                                UserLine::authored(" to track the rest."),
                            ]))
                    }),
                    LockOutcome::Published => failure.map_diagnostic(|diagnostic| {
                        diagnostic.with_detail(
                            "The added paths were already published to gat.lock; tracking \
                             completed but metadata cleanup is incomplete.",
                        )
                    }),
                }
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
            gat_engine::RepositoryMutationError::ReconcileGitIgnore {
                source: Box::new(
                    gat_io::StateStoreError::InvalidRow {
                        detail: "SENTINEL".into(),
                    }
                    .into(),
                ),
            },
        ))
        .into();
        assert_eq!(
            failure.diagnostic().summary(),
            "Gat couldn't reconcile .gitignore"
        );
        assert!(
            failure
                .diagnostic()
                .detail()
                .unwrap()
                .contains("already published")
        );
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
    }

    #[test]
    fn a_failed_publication_says_what_became_of_the_lock() {
        let detail = |lock| {
            let failure: Failure = AddError::RepositoryMutation(Box::new(
                gat_engine::RepositoryMutationError::Publish {
                    lock,
                    source: Box::new(
                        gat_io::StateStoreError::InvalidRow {
                            detail: String::new(),
                        }
                        .into(),
                    ),
                },
            ))
            .into();
            failure.diagnostic().detail().unwrap()
        };
        assert!(!detail(LockOutcome::Unchanged).contains("gat.lock"));
        assert!(detail(LockOutcome::Uncertain).contains("only some of the added paths"));
        assert!(detail(LockOutcome::Published).contains("already published"));
    }
}
