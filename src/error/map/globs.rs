//! `Failure` mapping for `gat_core::globs` errors.

use super::super::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_core::globs::GlobError;

fn glob_diagnostic(err: &GlobError) -> Diagnostic {
    match err {
        GlobError::InvalidLexicalSyntax { pattern, .. } => {
            Diagnostic::new("That pattern is not a valid path pattern")
                .with_subject(UserLine::identifier(pattern))
                .with_hint(
                    "Patterns must be relative, use `/` separators, and stay inside the \
             repository (no leading `/`, `..`, or drive letters).",
                )
        }
        // Deliberately does not interpolate `source` (a
        // `glob::PatternError`) into the diagnostic text: its
        // `Display` is parser-library wording ("wildcards are either
        // regular `*` or recursive `**`", byte offsets, ...), not
        // something Gat has authored for users. The
        // pattern itself is still named via `subject`.
        GlobError::InvalidGlobSyntax { pattern, .. } => {
            Diagnostic::new("That pattern is not a valid glob pattern")
                .with_subject(UserLine::identifier(pattern))
                .with_hint(
                    "Close every `[...]`, and use `**` only as a whole path component, as in \
             `data/**/*.bin`.",
                )
        }
    }
}

impl From<GlobError> for Failure {
    fn from(err: GlobError) -> Self {
        Self::new(glob_diagnostic(&err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden;
    use gat_core::globs::GatGlobPattern;

    /// The rejected pattern is named, but the parser's own wording (the
    /// `glob::PatternError`/`LexicalPathError` source text) never renders.
    #[test]
    fn invalid_patterns_name_the_pattern_without_leaking_the_source_text() {
        for pattern in ["data/[", "data**", "../escape.bin"] {
            let err = GatGlobPattern::parse(pattern).unwrap_err();
            let source_text = match &err {
                GlobError::InvalidGlobSyntax { source, .. } => source.to_string(),
                GlobError::InvalidLexicalSyntax { source, .. } => source.to_string(),
            };
            let failure: Failure = err.into();
            assert_eq!(failure.diagnostic().subject(), Some(pattern));
            assert_sentinel_hidden(&failure, &source_text);
        }
    }

    /// Both mistakes are the same parser error, so the hint names both rules.
    #[test]
    fn the_syntax_hint_names_the_rules_a_pattern_can_break() {
        for pattern in ["data/[", "data**", "data/***"] {
            let failure: Failure = GatGlobPattern::parse(pattern).unwrap_err().into();
            let hints = failure.diagnostic().hints();
            assert!(hints[0].contains("`[...]`"), "{hints:?}");
            assert!(hints[0].contains("`**` only as a whole"), "{hints:?}");
        }
    }
}
