//! Shared diagnostics for mount mutation and snapshot-barrier recovery failures.

use super::super::{Diagnostic, ErrorCode, Failure};
use gat_engine::{MountRecoveryFailureKind, MountWorkflowError};

impl From<MountWorkflowError> for Failure {
    fn from(error: MountWorkflowError) -> Self {
        if let MountWorkflowError::Path(error) = error {
            return error.into();
        }
        Self::with_source(recovery_diagnostic(error.recovery_failure_kind()), error)
    }
}

pub(super) fn recovery_diagnostic(kind: MountRecoveryFailureKind) -> Diagnostic {
    match kind {
        MountRecoveryFailureKind::Conflict => Diagnostic::new(
            ErrorCode::Conflict,
            "Repository changes conflict with a pending mount",
        )
        .with_hint("Preserve the mount journal and staged data. Restore the configuration and lock from before the interruption and retry."),
        MountRecoveryFailureKind::InterruptedTransaction => Diagnostic::new(
            ErrorCode::RepairRequired,
            "Could not read the pending mount transaction journal",
        )
        .with_hint(
            "Check access to the pending transaction files and use a compatible Gat version. \
             Preserve the journal and staged data for recovery.",
        ),
        MountRecoveryFailureKind::Persistence => Diagnostic::new(
            ErrorCode::FilesystemUnavailable,
            "Could not persist mount transaction state",
        )
        .with_hint("Check filesystem access and available space before retrying the command."),
        MountRecoveryFailureKind::RepositoryState => Diagnostic::new(
            ErrorCode::FilesystemUnavailable,
            "Could not update repository mount state",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden_but_retained;

    #[test]
    fn reserved_mount_rows_report_an_invalid_path() {
        let error =
            MountWorkflowError::Path(gat_engine::WorktreePathError::ForbiddenInfrastructurePath {
                path: "models/.git/config".into(),
            });
        let failure = Failure::from(error);
        assert_eq!(failure.diagnostic().code(), ErrorCode::InvalidPath);
    }

    #[test]
    fn mount_paths_use_the_worktree_diagnostic_without_rendering_io_details() {
        let error = MountWorkflowError::Path(gat_engine::WorktreePathError::Io {
            operation: "opening",
            path: "SENTINEL_PATH".into(),
            source: std::io::Error::other("SENTINEL_SOURCE"),
        });
        let failure = Failure::from(error);
        assert_sentinel_hidden_but_retained(&failure, "SENTINEL_SOURCE");
        assert_eq!(failure.diagnostic().subject(), None);
    }

    #[test]
    fn workflow_sources_hide_their_technical_text_but_retain_it() {
        const SENTINEL: &str = "SENTINEL-mount-workflow-technical";
        let source = || -> Box<dyn std::error::Error + Send + Sync> {
            Box::new(std::io::Error::other(SENTINEL))
        };
        let cases = [
            (
                MountWorkflowError::ReadJournal { source: source() },
                ErrorCode::RepairRequired,
            ),
            (
                MountWorkflowError::WriteJournal { source: source() },
                ErrorCode::FilesystemUnavailable,
            ),
            (
                MountWorkflowError::ReplayRows { source: source() },
                ErrorCode::FilesystemUnavailable,
            ),
        ];
        for (error, expected) in cases {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().code(), expected);
            assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }
    }
}
