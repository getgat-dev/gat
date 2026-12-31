//! Repository-wide newline policy primitives: a single, small place defines
//! what counts as a line terminator so every line-oriented reader/editor
//! applies the same `\r\n` handling.
//!
//! The policy is:
//! 1. Both `LF` (`\n`) and `CRLF` (`\r\n`) are accepted line terminators
//!    wherever line-oriented text is a supported input.
//! 2. A `CR` is only ever treated as part of a terminator when it
//!    immediately precedes the terminating `LF`; a bare `CR` elsewhere is
//!    data and must never be silently trimmed.
//! 3. Gat-owned canonical formats (e.g. `gat.lock`) are always written with
//!    `LF` only; CRLF is accepted on read but never produced on write.
//! 4. Editing a file gat doesn't own outright (Git hooks, `.gitignore`,
//!    `.git/info/attributes`, ...) must preserve that file's
//!    existing newline convention rather than normalizing it.
//!
//! These helpers are intentionally allocation-free and streaming-friendly
//! (they operate on borrowed byte slices) so adopting them doesn't
//! reintroduce whole-document buffering on bounded-memory paths.

/// Strips exactly one trailing `"\r\n"` or `"\n"` terminator from `line`, if
/// present. A bare trailing `"\r"` is not a terminator and stays as data.
#[must_use]
pub fn strip_terminator(line: &[u8]) -> &[u8] {
    match line.strip_suffix(b"\n") {
        Some(rest) => rest.strip_suffix(b"\r").unwrap_or(rest),
        None => line,
    }
}

/// The lines of `text` without their terminators, as [`str::lines`] would
/// split them, for a file that need not be UTF-8.
pub fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split_inclusive(|byte| *byte == b'\n')
        .map(strip_terminator)
}

/// The line-ending convention already used by a shared/user-owned file, so
/// an editor (e.g. [`crate::managed_block`]) can preserve it rather than
/// normalizing the whole file to gat's own canonical style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eol {
    /// `"\n"` only.
    Lf,
    /// `"\r\n"`.
    Crlf,
}

impl Eol {
    /// The literal terminator string for this style.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }

    /// Detects the convention already used by `existing`: `Crlf` if the
    /// first `"\n"` found is immediately preceded by `"\r"`, `Lf`
    /// otherwise (including when `existing` has no newline at all -- a
    /// new/empty file defaults to gat's own canonical `Lf` style).
    #[must_use]
    pub fn detect(existing: &[u8]) -> Self {
        let first = existing.split_inclusive(|byte| *byte == b'\n').next();
        if first.is_some_and(|line| line.ends_with(b"\r\n")) {
            Self::Crlf
        } else {
            Self::Lf
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_terminator_removes_lf() {
        assert_eq!(strip_terminator(b"foo\n"), b"foo");
    }

    #[test]
    fn strip_terminator_removes_crlf() {
        assert_eq!(strip_terminator(b"foo\r\n"), b"foo");
    }

    #[test]
    fn strip_terminator_leaves_bare_cr_untouched() {
        assert_eq!(strip_terminator(b"foo\r"), b"foo\r");
    }

    #[test]
    fn strip_terminator_leaves_unterminated_line_untouched() {
        assert_eq!(strip_terminator(b"foo"), b"foo");
    }

    #[test]
    fn strip_terminator_leaves_embedded_cr_untouched() {
        assert_eq!(strip_terminator(b"fo\ro\n"), b"fo\ro");
    }

    #[test]
    fn eol_detect_lf() {
        assert_eq!(Eol::detect(b"a\nb\n"), Eol::Lf);
    }

    #[test]
    fn eol_detect_crlf() {
        assert_eq!(Eol::detect(b"a\r\nb\r\n"), Eol::Crlf);
    }

    #[test]
    fn eol_detect_defaults_to_lf_without_newline() {
        assert_eq!(Eol::detect(b"no newline here"), Eol::Lf);
        assert_eq!(Eol::detect(b""), Eol::Lf);
    }
}
