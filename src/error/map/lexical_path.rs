//! `Failure` mapping for `gat_core::lexical_path` errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_core::lexical_path::LexicalPathError;

pub(super) fn lexical_path_diagnostic(err: &LexicalPathError) -> Diagnostic {
    match err {
        LexicalPathError::EmptyPath { input } => Diagnostic::new(
            ErrorCode::InvalidPath,
            "This path must not be the repository root",
        )
        .with_subject(UserLine::path_text(input))
        .with_hint("Name a specific path under the repository root, not the root itself."),
        LexicalPathError::NonUtf8 { display } => Diagnostic::new(
            ErrorCode::InvalidPath,
            "This path contains non-UTF-8 characters",
        )
        .with_subject(UserLine::path_text(display))
        .with_hint("Gat paths must be valid UTF-8."),
        LexicalPathError::NotRelative { input } => {
            Diagnostic::new(ErrorCode::InvalidPath, "This path must be relative")
                .with_subject(UserLine::path_text(input))
                .with_hint("Remove the leading separator or drive prefix.")
        }
        LexicalPathError::ParentTraversal { input } => Diagnostic::new(
            ErrorCode::PathOutsideRepository,
            "This path escapes the repository root (contains `..`)",
        )
        .with_subject(UserLine::path_text(input))
        .with_hint("Remove the `..` component; Gat paths must stay inside the repository."),
        LexicalPathError::Nul { input } => Diagnostic::new(
            ErrorCode::InvalidPath,
            "This path contains a NUL character",
        )
        .with_subject(UserLine::path_text(input))
        .with_hint("Remove the NUL character; no supported filesystem can store it."),
        LexicalPathError::OutsideRepository { input } => Diagnostic::new(
            ErrorCode::PathOutsideRepository,
            "This path is outside the repository",
        )
        .with_subject(UserLine::path_text(input))
        .with_hint("Paths are relative to the current directory and must stay inside the repository's working tree."),
        LexicalPathError::WorkingDirectoryNotInWorkTree { directory } => Diagnostic::new(
            ErrorCode::InvalidPath,
            "Relative paths need a current directory in the working tree",
        )
        .with_subject(UserLine::path_text(directory))
        .with_hint("Run Gat from the working tree, not from Gat or Git directories, or pass an absolute path."),
    }
}

impl From<LexicalPathError> for Failure {
    fn from(err: LexicalPathError) -> Self {
        Self::new(lexical_path_diagnostic(&err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_path_names_the_input_and_says_how_to_fix_it() {
        let failure: Failure = LexicalPathError::EmptyPath {
            input: ".".to_string(),
        }
        .into();
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::InvalidPath);
        assert_eq!(
            diagnostic.summary(),
            "This path must not be the repository root"
        );
        assert_eq!(diagnostic.subject(), Some("."));
        assert_eq!(
            diagnostic.hints(),
            ["Name a specific path under the repository root, not the root itself."]
        );
    }
}
