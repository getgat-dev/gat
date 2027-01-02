//! `Failure` mapping for worktree path errors.

use super::super::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_engine::WorktreePathError;

pub(super) fn infrastructure_path_diagnostic() -> Diagnostic {
    Diagnostic::new(
        "This path is reserved by Gat or Git",
    )
    .with_hint("Gat reserves `.git` at any depth, and `.gat`, `gat.lock`, `gat.yaml`, `.gitignore`, and `.gatignore` at the root, including names a filesystem can resolve to them, such as `git~1`.")
}

pub(super) fn not_materializable_diagnostic() -> Diagnostic {
    Diagnostic::new("Path cannot be represented on this host").with_hint(
        "Windows reads the start of this path as a drive. Rename the path on another system.",
    )
}

pub(super) fn symlink_ancestor_diagnostic() -> Diagnostic {
    Diagnostic::new("Path traverses a symlinked ancestor directory")
        .with_hint("Remove or replace the symlinked ancestor directory before retrying.")
}

pub(super) fn nested_repository_diagnostic() -> Diagnostic {
    Diagnostic::new("This path is inside a nested Git repository")
        .with_hint("Run Gat from inside that repository to track its files.")
}

pub(super) fn symlink_diagnostic() -> Diagnostic {
    Diagnostic::new("Gat does not track symlinks")
        .with_hint("Pass the symlink's real target to track it.")
}

pub(super) fn rename_recovery_diagnostic() -> Diagnostic {
    Diagnostic::new("Could not restore a temporarily renamed entry")
        .with_hint("Preserve this file or directory and inspect gat.lock before moving it back.")
}

pub(super) fn worktree_path_diagnostic(err: &WorktreePathError) -> Diagnostic {
    match err {
        WorktreePathError::NotMaterializable { path } => {
            not_materializable_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::SymlinkAncestor { path, .. } => {
            symlink_ancestor_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::NestedRepository { path } => {
            nested_repository_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::ForbiddenInfrastructurePath { path } => {
            infrastructure_path_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::UnsupportedLeafSymlink { path } => {
            symlink_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::RenameRecovery { path, .. } => {
            rename_recovery_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::Io { path, source, .. } => {
            super::io_diagnostic(source, "Could not access this path")
                .with_subject(UserLine::gat_path(path))
        }
    }
}

impl From<WorktreePathError> for Failure {
    fn from(err: WorktreePathError) -> Self {
        Self::new(worktree_path_diagnostic(&err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_categories_and_the_tracked_path_survive_while_the_source_stays_technical() {
        for (kind, cause) in [
            (
                std::io::ErrorKind::PermissionDenied,
                Some("Permission denied."),
            ),
            (
                std::io::ErrorKind::StorageFull,
                Some("The storage device is full."),
            ),
            (std::io::ErrorKind::NotFound, None),
        ] {
            let failure: Failure = gat_engine::WorktreePathError::Io {
                operation: "SENTINEL_OPERATION",
                path: gat_core::lexical_path::GatPath::parse_canonical("data/a.bin").unwrap(),
                source: std::io::Error::new(kind, "SENTINEL_SOURCE"),
            }
            .into();
            assert_eq!(failure.diagnostic().detail().as_deref(), cause);
            assert_eq!(failure.diagnostic().subject(), Some("data/a.bin"));
            super::super::assert_sentinel_hidden(&failure, "SENTINEL_SOURCE");
            super::super::assert_sentinel_hidden(&failure, "SENTINEL_OPERATION");
        }
    }

    #[test]
    fn an_unrepresentable_path_is_not_said_to_leave_the_repository() {
        let failure: Failure = WorktreePathError::NotMaterializable {
            path: "c:model.bin".into(),
        }
        .into();
        assert_eq!(failure.diagnostic().subject(), Some("c:model.bin"));
        let hints = failure.diagnostic().hints();
        assert!(hints[0].contains("drive"), "{hints:?}");
        assert!(!hints[0].contains("inside"), "{hints:?}");
    }
}
