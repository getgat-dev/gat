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
    .with_hint("Root `.git`, `.gat`, `gat.lock`, and `gat.yaml` paths can never be tracked.")
}

pub(super) fn symlink_diagnostic() -> Diagnostic {
    Diagnostic::new(
        ErrorCode::UnsupportedFileType,
        "This path is a symlink; gat does not track symlinks",
    )
    .with_hint("Pass the symlink's real target instead, if you want gat to track it.")
}

/// The product classification of a worktree path failure.
pub(super) fn worktree_path_code(err: &WorktreePathError) -> ErrorCode {
    match err {
        WorktreePathError::NotMaterializable { .. } | WorktreePathError::SymlinkAncestor { .. } => {
            ErrorCode::PathOutsideRepository
        }
        WorktreePathError::ForbiddenInfrastructurePath { .. } => ErrorCode::InvalidPath,
        WorktreePathError::UnsupportedLeafSymlink { .. } => ErrorCode::UnsupportedFileType,
        WorktreePathError::Io { source, .. } => super::io_code(source),
        WorktreePathError::Internal { .. } => ErrorCode::Internal,
    }
}

impl From<WorktreePathError> for Failure {
    fn from(err: WorktreePathError) -> Self {
        let code = worktree_path_code(&err);
        match &err {
            WorktreePathError::NotMaterializable { path } => Self::expected(
                Diagnostic::new(code, "Path cannot be represented on this host")
                    .with_subject(UserLine::path_text(path))
                    .with_hint(STAY_INSIDE_REPOSITORY_HINT),
            ),
            WorktreePathError::SymlinkAncestor { path, .. } => Self::expected(
                Diagnostic::new(code, "Path traverses a symlinked ancestor directory")
                    .with_subject(UserLine::path_text(path))
                    .with_hint(
                        "Remove or replace the symlinked ancestor directory before retrying.",
                    ),
            ),
            WorktreePathError::ForbiddenInfrastructurePath { path } => Self::expected(
                infrastructure_path_diagnostic().with_subject(UserLine::path_text(path)),
            ),
            WorktreePathError::UnsupportedLeafSymlink { path } => {
                Self::expected(symlink_diagnostic().with_subject(UserLine::path_text(path)))
            }
            WorktreePathError::Io { path, .. } => Self::with_source(
                Diagnostic::new(code, "Could not access this path")
                    .with_subject(UserLine::path(path)),
                err,
            ),
            WorktreePathError::Internal { .. } => Self::internal(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_categories_and_safe_path_context_survive_without_source_text() {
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
                path: "unsafe\n\u{1b}[31m.bin".into(),
                source: std::io::Error::new(kind, "SENTINEL_SOURCE"),
            }
            .into();
            let diagnostic = failure.diagnostic();
            assert_eq!(diagnostic.code(), expected);
            let subject = diagnostic.subject().unwrap();
            assert!(!subject.contains('\n'));
            assert!(!subject.contains('\u{1b}'));
            assert!(!diagnostic.summary().contains("SENTINEL"));
            assert!(failure.technical_source().is_some());
        }
    }
}
