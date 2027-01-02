//! `Failure` mapping for `gat_command::MoveError`.

use super::super::super::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_command::MoveError;
use gat_engine::{LockOutcome, WorktreeMoveError, WorktreeRollbackError};

impl From<MoveError> for Failure {
    fn from(err: MoveError) -> Self {
        match err {
            MoveError::MountOwned(source) => source.into(),
            MoveError::Path(source) => source.into(),
            MoveError::Acquisition(source) => (*source).into(),
            MoveError::PathPolicy(source) => source.into(),
            MoveError::RepositoryMutation(source) => (*source).into(),
            MoveError::SourceNotTracked { ref path } => Self::new(Diagnostic::new("This path is not tracked by Gat")
                    .with_subject(UserLine::gat_path(path))
                    .with_hint(UserLine::run_hint(
                        "gat ls-files --path . -o",
                        " at the repository root to check all tracked paths.",
                    ))),
            MoveError::DestinationTracked { ref dst, .. } => Self::new(Diagnostic::new(
                    "The destination is already tracked by Gat",
                )
                .with_subject(UserLine::gat_path(dst))
                .with_hint("Choose a different destination, or back up any local changes before using `--force` to replace it.")),
            MoveError::Worktree(source) => worktree_move_failure(*source),
            MoveError::RolledBack { src, source, .. } => {
                Self::from(*source).map_diagnostic(|diagnostic| {
                    diagnostic
                        .with_detail(
                            "The working-tree rename was rolled back after tracking-state \
                             publication failed.",
                        )
                        .with_subject(UserLine::gat_path(&src))
                        .with_hint(
                            "Inspect gat.lock and the restored source before retrying the move.",
                        )
                })
            }
            MoveError::RollbackFailed {
                ref src,
                ref dst,
                ref rollback_source,
                ref backup,
                ..
            } => {
                const SUMMARY: &str =
                    "Tracking-state publication and the move rollback both failed";
                let cause = match &**rollback_source {
                    WorktreeRollbackError::RestoreDestination(source) => {
                        return Self::new(restore_destination_diagnostic(source).with_detail(
                                "The source was restored, but the original destination remains \
                                 in its recovery backup.",
                            ));
                    }
                    WorktreeRollbackError::Rename { source, .. } => {
                        super::super::io_diagnostic(source, SUMMARY)
                    }
                    WorktreeRollbackError::Path(source @ gat_engine::WorktreePathError::RenameRecovery { .. }) => {
                        return Self::new(super::super::worktree_path::worktree_path_diagnostic(source).with_detail(SUMMARY));
                    }
                    WorktreeRollbackError::Path(source) => {
                        super::super::worktree_path::worktree_path_diagnostic(source).reframe(SUMMARY)
                    }
                };
                let diagnostic = cause
                .with_subject(UserLine::gat_path(dst))
                .with_detail(
                    "The rename completed; the moved path was not restored to its original \
                     location.",
                )
                .with_detail(UserLine::compose([
                    UserLine::authored("Original path: "),
                    UserLine::gat_path(src),
                ]))
                .with_hint(reconcile_tracking_hint());
                // Nothing else points the user to the replaced file.
                let diagnostic = match backup {
                    Some(backup) => diagnostic.with_detail(UserLine::compose([
                        UserLine::authored("Backup of the replaced destination: "),
                        UserLine::path(backup),
                    ])),
                    None => diagnostic,
                };
                Self::new(diagnostic)
            }
            MoveError::Published { src, dst, source }
                if source.lock_outcome() == LockOutcome::Uncertain =>
            {
                Self::from(*source).map_diagnostic(|diagnostic| {
                    diagnostic
                        .without_hints()
                        .with_subject(UserLine::gat_path(&dst))
                        .with_detail(UserLine::compose([
                            UserLine::authored("The working-tree move completed from "),
                            UserLine::gat_path(&src),
                            UserLine::authored(" to "),
                            UserLine::gat_path(&dst),
                            UserLine::authored("; gat.lock may record only part of it."),
                        ]))
                        .with_hint(reconcile_tracking_hint())
                })
            }
            MoveError::Published { src, dst, source } => {
                Self::from(*source).map_diagnostic(|diagnostic| {
                    diagnostic
                        .without_hints()
                        .with_subject(UserLine::gat_path(&dst))
                        .with_detail(UserLine::compose([
                            UserLine::authored(
                                "The working-tree move and gat.lock publication completed from ",
                            ),
                            UserLine::gat_path(&src),
                            UserLine::authored(" to "),
                            UserLine::gat_path(&dst),
                            UserLine::authored("; metadata cleanup is incomplete."),
                        ]))
                        .with_hint(UserLine::compose([
                            UserLine::authored(
                                "Repeating the original move does not resume metadata cleanup. \
                                 Inspect the moved files and tracking state before running ",
                            ),
                            UserLine::command("gat sync"),
                            UserLine::authored("."),
                        ]))
                })
            }
        }
    }
}

fn reconcile_tracking_hint() -> UserLine {
    UserLine::compose([
        UserLine::authored(
            "Preserve the moved files and inspect gat.lock. If the original path is \
             still tracked, use ",
        ),
        UserLine::command("gat rm --cached"),
        UserLine::authored(" for that path, then "),
        UserLine::command("gat add"),
        UserLine::authored(" for the destination to reconcile tracking."),
    ])
}

fn worktree_move_failure(error: WorktreeMoveError) -> Failure {
    let (path, source, summary) = match error {
        WorktreeMoveError::ParentSpelling { ref dst, .. } => {
            return Failure::new(
                Diagnostic::new("Moving one entry cannot rename its parent directory")
                    .with_subject(UserLine::gat_path(dst))
                    .with_hint("Use the existing spelling of the parent or rename the directory separately."),
            );
        }
        WorktreeMoveError::DestinationIsDirectory { ref dst } => {
            return Failure::new(
                Diagnostic::new(
                    "The destination is an existing directory",
                )
                .with_subject(UserLine::gat_path(dst))
                .with_hint(
                    "Name the destination path explicitly; moving into a directory is unsupported.",
                ),
            );
        }
        WorktreeMoveError::DestinationExists { ref dst } => {
            return Failure::new(
                Diagnostic::new("The destination already exists")
                    .with_subject(UserLine::gat_path(dst))
                    .with_hint("Choose a different destination, or back up the existing file before using `--force` to replace it."),
            );
        }
        WorktreeMoveError::Path(source) => return source.into(),
        WorktreeMoveError::RestoreDestination(source) => return source.into(),
        WorktreeMoveError::CreateParent {
            ref path,
            ref source,
        } => (
            path,
            source,
            "Could not create the move destination's parent directory",
        ),
        WorktreeMoveError::Rename {
            ref dst,
            ref source,
            ..
        } => (dst, source, "Could not rename the working-tree path"),
    };
    let diagnostic =
        super::super::io_diagnostic(source, summary).with_subject(UserLine::path_text(path));
    Failure::new(diagnostic)
}

fn restore_destination_diagnostic(error: &gat_engine::RestoreMoveDestinationError) -> Diagnostic {
    super::super::io_diagnostic(
        &error.source,
        "Could not restore the original move destination",
    )
    .with_subject(UserLine::path(&error.backup))
    .with_hint(
        "Preserve this recovery backup and restore the destination before retrying the move.",
    )
}

impl From<gat_engine::RestoreMoveDestinationError> for Failure {
    fn from(error: gat_engine::RestoreMoveDestinationError) -> Self {
        Self::new(restore_destination_diagnostic(&error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::GatPath;
    use gat_engine::RepositoryMutationError;

    fn path(value: &str) -> GatPath {
        GatPath::parse_canonical(value).unwrap()
    }

    fn publication_failure(lock: LockOutcome) -> RepositoryMutationError {
        RepositoryMutationError::Publish {
            lock,
            source: Box::new(
                gat_io::AtomicError::PublishFailed {
                    path: "SENTINEL_PHYSICAL_PATH".into(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "SENTINEL_SAVE",
                    ),
                }
                .into(),
            ),
        }
    }

    fn assert_safe(failure: &Failure) {
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
    }

    #[test]
    fn a_refused_destination_is_an_expected_conflict_that_says_what_to_do() {
        for (error, hint) in [
            (
                WorktreeMoveError::ParentSpelling {
                    src: path("Data/file"),
                    dst: path("data/unsafe\n\u{1b}[31m"),
                },
                "rename the directory separately",
            ),
            (
                WorktreeMoveError::DestinationExists {
                    dst: path("unsafe\n\u{1b}[31m"),
                },
                "--force",
            ),
            (
                WorktreeMoveError::DestinationIsDirectory {
                    dst: path("unsafe\n\u{1b}[31m"),
                },
                "explicitly",
            ),
        ] {
            let failure: Failure = MoveError::Worktree(Box::new(error)).into();
            let diagnostic = failure.diagnostic();
            assert!(diagnostic.hints().join(" ").contains(hint));
            assert!(!diagnostic.subject().unwrap().contains(['\n', '\u{1b}']));
        }
    }

    #[test]
    fn restore_failure_identifies_backup_without_exposing_io_details() {
        for rollback in [false, true] {
            let restore = gat_engine::RestoreMoveDestinationError {
                backup: "recovery\n\u{1b}[31m/destination".into(),
                source: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "SENTINEL_RESTORE",
                ),
            };
            let error = if rollback {
                MoveError::RollbackFailed {
                    src: path("original"),
                    dst: path("destination"),
                    save_source: Box::new(publication_failure(LockOutcome::Unchanged)),
                    rollback_source: Box::new(WorktreeRollbackError::RestoreDestination(restore)),
                    backup: None,
                }
            } else {
                MoveError::Worktree(Box::new(WorktreeMoveError::RestoreDestination(restore)))
            };
            let failure: Failure = error.into();
            assert_eq!(
                failure.diagnostic().summary(),
                "Could not restore the original move destination"
            );
            assert!(failure.diagnostic().subject().unwrap().contains("recovery"));
            assert!(
                !failure
                    .diagnostic()
                    .subject()
                    .unwrap()
                    .contains(['\n', '\u{1b}'])
            );
            assert!(failure.diagnostic().hints().join(" ").contains("backup"));
            assert_safe(&failure);
        }
    }

    #[test]
    fn rollback_outcomes_explain_where_the_file_is_and_preserve_causes() {
        let failure: Failure = MoveError::RolledBack {
            src: path("original"),
            dst: path("destination"),
            source: Box::new(publication_failure(LockOutcome::Unchanged)),
        }
        .into();
        assert_eq!(
            failure.diagnostic().summary(),
            "Gat couldn't publish the updated tracked state"
        );
        assert_eq!(failure.diagnostic().subject(), Some("original"));
        let detail = failure.diagnostic().detail().unwrap();
        assert!(detail.contains("Permission denied.") && detail.contains("rolled back"));
        assert_safe(&failure);

        let failure: Failure = MoveError::RollbackFailed {
            src: path("original"),
            dst: path("destination"),
            save_source: Box::new(publication_failure(LockOutcome::Unchanged)),
            rollback_source: Box::new(WorktreeRollbackError::Rename {
                src: "original".into(),
                dst: "destination".into(),
                source: std::io::Error::new(std::io::ErrorKind::StorageFull, "SENTINEL_ROLLBACK"),
            }),
            backup: Some("recovery\n\u{1b}[31m/destination".into()),
        }
        .into();
        assert_eq!(
            failure.diagnostic().summary(),
            "Tracking-state publication and the move rollback both failed"
        );
        assert_eq!(failure.diagnostic().subject(), Some("destination"));
        let detail = failure.diagnostic().detail().unwrap();
        assert!(detail.contains("The storage device is full."));
        assert!(detail.contains("not restored"));
        assert!(detail.contains("Backup of the replaced destination"));
        assert!(detail.contains("recovery") && !detail.contains('\u{1b}'));
        assert!(
            failure
                .diagnostic()
                .hints()
                .join(" ")
                .contains("rm --cached")
        );
        assert_safe(&failure);
        let failure: Failure = MoveError::RollbackFailed {
            src: path("original"),
            dst: path("destination"),
            save_source: Box::new(publication_failure(LockOutcome::Unchanged)),
            rollback_source: Box::new(WorktreeRollbackError::Path(
                gat_engine::WorktreePathError::Io {
                    operation: "SENTINEL_OPERATION",
                    path: path("destination"),
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "SENTINEL_ROLLBACK_PATH",
                    ),
                },
            )),
            backup: None,
        }
        .into();
        let detail = failure.diagnostic().detail().unwrap();
        assert!(detail.contains("Permission denied."));
        assert_eq!(failure.diagnostic().subject(), Some("destination"));
        assert_safe(&failure);
    }

    #[test]
    fn rename_and_parent_creation_classify_io_and_escape_path_context() {
        for create in [false, true] {
            let source = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "SENTINEL_IO");
            let unsafe_path = "destination
\u{1b}[31m"
                .to_owned();
            let error = if create {
                WorktreeMoveError::CreateParent {
                    path: unsafe_path,
                    source,
                }
            } else {
                WorktreeMoveError::Rename {
                    src: "original".into(),
                    dst: unsafe_path,
                    source,
                }
            };
            let failure: Failure = MoveError::Worktree(Box::new(error)).into();
            assert_eq!(
                failure.diagnostic().detail().as_deref(),
                Some("Permission denied.")
            );
            assert!(!failure.diagnostic().subject().unwrap().contains('\n'));
            assert!(!failure.diagnostic().subject().unwrap().contains('\u{1b}'));
            assert_safe(&failure);
        }
    }

    #[test]
    fn a_move_that_may_be_partly_recorded_says_so_and_how_to_reconcile_it() {
        let failure: Failure = MoveError::Published {
            src: path("original"),
            dst: path("destination"),
            source: Box::new(publication_failure(LockOutcome::Uncertain)),
        }
        .into();
        let detail = failure.diagnostic().detail().unwrap();
        assert!(detail.contains("gat.lock may record only part of it"));
        assert!(!detail.contains("publication completed"));
        let hint = failure.diagnostic().hints().join("\n");
        assert!(hint.contains("gat rm --cached"), "{hint}");
        assert_safe(&failure);
    }

    #[test]
    fn published_move_reports_metadata_failure_without_suggesting_the_original_retry() {
        let failure: Failure = MoveError::Published {
            src: path("original"),
            dst: path("destination"),
            source: Box::new(RepositoryMutationError::ReconcileGitIgnore {
                source: Box::new(
                    gat_io::StateStoreError::InvalidRow {
                        detail: "SENTINEL_STATE".into(),
                    }
                    .into(),
                ),
            }),
        }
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
                .contains("publication completed")
        );
        assert!(
            failure
                .diagnostic()
                .hints()
                .join(" ")
                .contains("does not resume")
        );
        assert_safe(&failure);
    }
}
