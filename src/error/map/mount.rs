//! Shared diagnostics for mount mutation and snapshot-barrier recovery failures.

use super::super::{Diagnostic, Failure};
use super::commands::repo_snapshot::acquisition_diagnostic;
use crate::presentation::UserLine;
use gat_engine::{GitIgnoreFailureKind, MountRecoveryFailureKind, MountWorkflowError};

impl From<MountWorkflowError> for Failure {
    fn from(error: MountWorkflowError) -> Self {
        match error {
            MountWorkflowError::Path(error) => error.into(),
            MountWorkflowError::PublishConfig { source } => (*source).into(),
            error => Self::new(acquisition_diagnostic(&error.failure_kind())),
        }
    }
}

/// Commands that change nothing cannot finish the mount change themselves.
pub(super) fn pending_diagnostic() -> Diagnostic {
    Diagnostic::new("A mount change is unfinished")
        .with_detail(
            "Another Gat command is still applying it, or was interrupted. Until it completes, \
             the configuration and `gat.lock` may not match.",
        )
        .with_hint(UserLine::run_hint(
            "gat mount list",
            " to complete it, then retry.",
        ))
}

/// The mount change is published before `.gitignore` is touched.
pub(super) fn gitignore_diagnostic(kind: &GitIgnoreFailureKind) -> Diagnostic {
    super::sync::classify_gitignore(kind)
        .reframe("Gat couldn't reconcile .gitignore")
        .with_detail("The mount change itself is complete.")
}

pub(super) fn recovery_diagnostic(kind: MountRecoveryFailureKind) -> Diagnostic {
    match kind {
        MountRecoveryFailureKind::Conflict => Diagnostic::new(
            "Repository changes conflict with a pending mount",
        )
        .with_hint("Preserve the mount journal and staged data. Restore the configuration and lock from before the interruption and retry."),
        MountRecoveryFailureKind::InterruptedTransaction => Diagnostic::new(
            "Could not read the pending mount transaction journal",
        )
        .with_hint(
            "Check access to the pending transaction files and use a compatible Gat version. \
             Preserve the journal and staged data for recovery.",
        ),
        MountRecoveryFailureKind::Persistence => Diagnostic::new(
            "Could not persist mount transaction state",
        )
        .with_hint("Check filesystem access and available space before retrying the command."),
        MountRecoveryFailureKind::RepositoryState => Diagnostic::new(
            "Could not update repository mount state",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden;

    #[test]
    fn reserved_mount_rows_report_an_invalid_path() {
        let error =
            MountWorkflowError::Path(gat_engine::WorktreePathError::ForbiddenInfrastructurePath {
                path: "models/.git/config".into(),
            });
        let failure = Failure::from(error);
        assert_eq!(
            failure.diagnostic().summary(),
            "This path is reserved by Gat or Git"
        );
    }

    #[test]
    fn mount_paths_use_the_worktree_diagnostic_without_rendering_io_details() {
        let error = MountWorkflowError::Path(gat_engine::WorktreePathError::Io {
            operation: "opening",
            path: gat_core::lexical_path::GatPath::parse_canonical("data/a.bin").unwrap(),
            source: std::io::Error::other("SENTINEL_SOURCE"),
        });
        let failure = Failure::from(error);
        assert_sentinel_hidden(&failure, "SENTINEL_SOURCE");
        assert_eq!(failure.diagnostic().subject(), Some("data/a.bin"));
    }

    #[test]
    fn a_busy_repository_is_reported_as_such_during_mount_changes_and_recovery() {
        let busy = || MountWorkflowError::Acquire {
            source: gat_io::AtomicError::LockTimedOut {
                path: "SENTINEL_LOCK".into(),
            },
        };
        for failure in [
            Failure::from(busy()),
            gat_engine::RepoSnapshotError::from(busy()).into(),
            gat_engine::RepositoryError::PendingMountRecovery(Box::new(busy())).into(),
        ] {
            assert_eq!(
                failure.diagnostic().summary(),
                "Another Gat process is modifying this repository"
            );
            assert_sentinel_hidden(&failure, "SENTINEL_LOCK");
        }
    }

    #[test]
    fn a_rejected_mount_configuration_names_its_problem() {
        let failure = Failure::from(MountWorkflowError::PublishConfig {
            source: Box::new(gat_engine::RepositoryError::UndefinedResourceRemote {
                name: "origin".into(),
            }),
        });
        assert_eq!(
            failure.diagnostic().summary(),
            "This change would leave an undefined remote"
        );
        assert_eq!(failure.diagnostic().subject(), Some("origin"));
    }

    #[test]
    fn a_failed_gitignore_update_names_its_cause_and_the_completed_change() {
        const SENTINEL: &str = "SENTINEL-mount-gitignore-technical";
        let failure = |source: gat_io::GitIgnoreFileError| {
            Failure::from(MountWorkflowError::ReconcileGitIgnore {
                source: Box::new(source.into()),
            })
        };
        for (source, cause) in [
            (
                gat_io::GitIgnoreFileError::NotRegularFile {
                    path: SENTINEL.into(),
                },
                ".gitignore is not a regular file.",
            ),
            (
                gat_io::GitIgnoreFileError::Read {
                    path: SENTINEL.into(),
                    source: std::io::Error::other(SENTINEL),
                },
                "Could not reconcile .gitignore.",
            ),
        ] {
            let failure = failure(source);
            let diagnostic = failure.diagnostic();
            assert_eq!(diagnostic.summary(), "Gat couldn't reconcile .gitignore");
            let detail = diagnostic.detail().unwrap();
            assert!(detail.contains(cause), "{detail}");
            assert!(detail.contains("The mount change itself is complete."));
            assert_sentinel_hidden(&failure, SENTINEL);
        }
    }

    #[test]
    fn workflow_sources_hide_their_technical_text() {
        const SENTINEL: &str = "SENTINEL-mount-workflow-technical";
        let source = || -> Box<dyn std::error::Error + Send + Sync> {
            Box::new(std::io::Error::other(SENTINEL))
        };
        let cases = [
            (
                MountWorkflowError::ReadJournal { source: source() },
                "Could not read the pending mount transaction journal",
            ),
            (
                MountWorkflowError::WriteJournal { source: source() },
                "Could not persist mount transaction state",
            ),
            (
                MountWorkflowError::ReplayRows { source: source() },
                "Could not update repository mount state",
            ),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().summary(), expected);
            assert_sentinel_hidden(&failure, SENTINEL);
        }
    }
}
