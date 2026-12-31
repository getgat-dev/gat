//! `Failure` mapping for worktree path errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_engine::WorktreePathError;

pub(super) const STAY_INSIDE_REPOSITORY_HINT: &str =
    "Pass a path that stays inside the repository root.";

pub(super) fn infrastructure_path_diagnostic() -> Diagnostic {
    Diagnostic::new(
        ErrorCode::InvalidPath,
        "This path is reserved by Gat or Git",
    )
    .with_hint("Gat reserves `.git` at any depth and `.gat`, `gat.lock`, `gat.yaml`, `.gitignore`, and `.gatignore` at the root.")
}

pub(super) fn symlink_diagnostic() -> Diagnostic {
    Diagnostic::new(
        ErrorCode::UnsupportedFileType,
        "Gat does not track symlinks",
    )
    .with_hint("Pass the symlink's real target to track it.")
}

/// The diagnostic for a worktree path failure, and with it the failure's one
/// error code.
fn worktree_path_diagnostic(err: &WorktreePathError) -> Diagnostic {
    match err {
        WorktreePathError::NotMaterializable { path } => Diagnostic::new(
            ErrorCode::PathOutsideRepository,
            "Path cannot be represented on this host",
        )
        .with_subject(UserLine::path_text(path))
        .with_hint(STAY_INSIDE_REPOSITORY_HINT),
        WorktreePathError::SymlinkAncestor { path, .. } => Diagnostic::new(
            ErrorCode::PathOutsideRepository,
            "Path traverses a symlinked ancestor directory",
        )
        .with_subject(UserLine::path_text(path))
        .with_hint("Remove or replace the symlinked ancestor directory before retrying."),
        WorktreePathError::NestedRepository { path } => Diagnostic::new(
            ErrorCode::InvalidPath,
            "This path is inside a nested Git repository",
        )
        .with_subject(UserLine::path_text(path))
        .with_hint("Run Gat from inside that repository to track its files."),
        WorktreePathError::ForbiddenInfrastructurePath { path } => {
            infrastructure_path_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::UnsupportedLeafSymlink { path } => {
            symlink_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::Io { path, source, .. } => {
            Diagnostic::new(super::io_code(source), "Could not access this path")
                .with_subject(UserLine::gat_path(path))
        }
    }
}

/// The product classification of a worktree path failure.
pub(super) fn worktree_path_code(err: &WorktreePathError) -> ErrorCode {
    worktree_path_diagnostic(err).code()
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
        for (kind, expected) in [
            (
                std::io::ErrorKind::PermissionDenied,
                ErrorCode::PermissionDenied,
            ),
            (std::io::ErrorKind::StorageFull, ErrorCode::StorageExhausted),
            (
                std::io::ErrorKind::NotFound,
                ErrorCode::FilesystemUnavailable,
            ),
        ] {
            let failure: Failure = gat_engine::WorktreePathError::Io {
                operation: "SENTINEL_OPERATION",
                path: gat_core::lexical_path::GatPath::parse_canonical("data/a.bin").unwrap(),
                source: std::io::Error::new(kind, "SENTINEL_SOURCE"),
            }
            .into();
            assert_eq!(failure.diagnostic().code(), expected);
            assert_eq!(failure.diagnostic().subject(), Some("data/a.bin"));
            super::super::assert_sentinel_hidden(&failure, "SENTINEL_SOURCE");
            super::super::assert_sentinel_hidden(&failure, "SENTINEL_OPERATION");
        }
    }
}
