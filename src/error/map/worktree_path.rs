//! `Failure` mapping for worktree path errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_engine::WorktreePathError;

pub(super) const STAY_INSIDE_REPOSITORY_HINT: &str =
    "Pass a path that stays inside the repository root.";

pub(super) fn infrastructure_path_diagnostic() -> Diagnostic {
    Diagnostic::new(
        ErrorCode::InvalidPath,
        "This path is gat/git infrastructure and can never be tracked",
    )
    .with_hint("Gat reserves `.git` at any depth and `.gat`, `gat.lock`, `gat.yaml`, `.gitignore`, and `.gatignore` at the root.")
}

pub(super) fn symlink_diagnostic() -> Diagnostic {
    Diagnostic::new(
        ErrorCode::UnsupportedFileType,
        "This path is a symlink; gat does not track symlinks",
    )
    .with_hint("Pass the symlink's real target instead, if you want gat to track it.")
}

/// The diagnostic for a worktree path failure, and with it the failure's one
/// error code; `None` for an internal invariant failure. The physical host
/// path of an I/O failure stays technical, like every other physical path.
fn worktree_path_diagnostic(err: &WorktreePathError) -> Option<Diagnostic> {
    Some(match err {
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
        .with_hint("Run gat from inside that repository to track its files."),
        WorktreePathError::ForbiddenInfrastructurePath { path } => {
            infrastructure_path_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::UnsupportedLeafSymlink { path } => {
            symlink_diagnostic().with_subject(UserLine::path_text(path))
        }
        WorktreePathError::Io { source, .. } => {
            Diagnostic::new(super::io_code(source), "Could not access this path")
        }
        WorktreePathError::Internal { .. } => return None,
    })
}

/// The product classification of a worktree path failure.
pub(super) fn worktree_path_code(err: &WorktreePathError) -> ErrorCode {
    worktree_path_diagnostic(err).map_or(ErrorCode::Internal, |diagnostic| diagnostic.code())
}

impl From<WorktreePathError> for Failure {
    fn from(err: WorktreePathError) -> Self {
        match worktree_path_diagnostic(&err) {
            None => Self::internal(err),
            Some(diagnostic) if matches!(err, WorktreePathError::Io { .. }) => {
                Self::with_source(diagnostic, err)
            }
            Some(diagnostic) => Self::expected(diagnostic),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_categories_survive_while_the_physical_path_and_source_stay_technical() {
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
                path: "/host/SENTINEL_PATH.bin".into(),
                source: std::io::Error::new(kind, "SENTINEL_SOURCE"),
            }
            .into();
            assert_eq!(failure.diagnostic().code(), expected);
            assert_eq!(failure.diagnostic().subject(), None);
            super::super::assert_sentinel_hidden_but_retained(&failure, "SENTINEL_SOURCE");
            super::super::assert_sentinel_hidden(&failure, "SENTINEL_PATH");
        }
    }
}
