//! Pure editing of marked blocks inside user-owned text files.

use crate::newline::Eol;
use std::ops::Range;

/// The line opening every block Gat manages in a file it shares with the
/// user: `.gitignore`, Git's attributes, a hook.
pub const BEGIN: &str = "# >>> gat >>>";
/// The line closing the block [`BEGIN`] opens.
pub const END: &str = "# <<< gat <<<";

fn push_body_with_eol(out: &mut String, body: &str, eol: Eol) {
    match eol {
        Eol::Lf => out.push_str(body),
        Eol::Crlf => {
            let mut rest = body;
            while let Some(idx) = rest.find('\n') {
                out.push_str(&rest[..idx]);
                out.push_str("\r\n");
                rest = &rest[idx + 1..];
            }
            out.push_str(rest);
        }
    }
}

/// Where a file holds its first complete marked block.
struct Markers {
    /// Both marker lines, including the closing one's terminator.
    block: Range<usize>,
    /// Between the marker lines.
    body: Range<usize>,
}

impl Markers {
    /// Restarting at an unmatched opening marker preserves malformed user text
    /// before an appended valid block.
    fn find(existing: &[u8]) -> Option<Self> {
        let mut opened = None;
        let mut offset = 0;
        for line in existing.split_inclusive(|byte| *byte == b'\n') {
            let end = offset + line.len();
            let is_marker = |marker: &str| {
                line.strip_prefix(marker.as_bytes())
                    .is_some_and(|rest| matches!(rest, b"" | b"\n" | b"\r\n"))
            };
            if is_marker(BEGIN) {
                opened = Some((offset, end));
            } else if is_marker(END)
                && let Some((start, body)) = opened
            {
                return Some(Self {
                    block: start..end,
                    body: body..offset,
                });
            }
            offset = end;
        }
        None
    }
}

/// A text file around its first complete marked block.
struct Marked<'a> {
    before: &'a str,
    body: &'a str,
    after: &'a str,
}

impl<'a> Marked<'a> {
    fn find(existing: &'a str) -> Option<Self> {
        let Markers { block, body } = Markers::find(existing.as_bytes())?;
        Some(Self {
            before: &existing[..block.start],
            body: &existing[body],
            after: &existing[block.end..],
        })
    }

    fn without_block(&self) -> String {
        [self.before, self.after].concat()
    }
}

/// `before` and `after` with `body` in a marked block between them.
fn with_body(before: &str, body: &str, after: &str, eol: Eol) -> String {
    let nl = eol.as_str();
    let mut out = String::with_capacity(
        before.len() + body.len() + after.len() + BEGIN.len() + END.len() + 3 * nl.len(),
    );
    out.push_str(before);
    if !before.is_empty() && !before.ends_with('\n') {
        out.push_str(nl);
    }
    out.push_str(BEGIN);
    out.push_str(nl);
    push_body_with_eol(&mut out, body, eol);
    out.push_str(END);
    out.push_str(nl);
    out.push_str(after);
    out
}

/// Replaces the marked block, or inserts one at byte `new_at` when there is
/// none, using the file's detected line endings.
/// `body` uses LF terminators and includes its final newline when nonempty.
/// Markers must occupy complete lines. Unmatched markers and inline marker
/// text are preserved and do not count as a block.
///
/// # Panics
///
/// Panics if a block is inserted and `new_at` is not on a character boundary
/// of `existing`.
#[must_use]
pub fn upsert(existing: &str, body: &str, new_at: usize) -> String {
    let (before, after) = Marked::find(existing).map_or_else(
        || existing.split_at(new_at),
        |marked| (marked.before, marked.after),
    );
    with_body(before, body, after, Eol::detect(existing))
}

/// Removes a marked block and its following line terminator, preserving
/// all other bytes, which need not be text. `None` means no complete pair of marker lines was present;
/// that case allocates nothing and requires no filesystem update.
#[must_use]
pub fn remove(existing: &[u8]) -> Option<Vec<u8>> {
    let Markers { block, .. } = Markers::find(existing)?;
    Some([&existing[..block.start], &existing[block.end..]].concat())
}

/// Returns the body between a complete pair of marker lines, excluding one line
/// terminator immediately after the opening marker.
#[must_use]
pub fn extract_body(existing: &str) -> Option<&str> {
    split(existing).1
}

/// Locate the user text preceding the block and the body [`extract_body`]
/// reads in one scan. When no complete block exists, return the whole file
/// and `None`.
#[must_use]
pub fn split(existing: &str) -> (&str, Option<&str>) {
    Marked::find(existing).map_or((existing, None), |marked| {
        (marked.before, Some(marked.body))
    })
}

/// What to do with a file so that it holds a wanted block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    /// It already does.
    Unchanged,
    /// Write these contents.
    Replace(String),
    /// Nothing would be left in it: remove it.
    Remove,
}

/// The edit after which `existing` holds `body` in its marked block, or no
/// block where `body` is empty. Line endings are not compared, so a block
/// that already holds the same lines is left as it stands, unread beyond
/// that comparison and never copied.
#[must_use]
pub fn converge(existing: &str, body: &str) -> Edit {
    let marked = Marked::find(existing);
    let updated = if body.is_empty() {
        let Some(marked) = marked else {
            return Edit::Unchanged;
        };
        marked.without_block()
    } else if marked
        .as_ref()
        .is_some_and(|marked| marked.body.lines().eq(body.lines()))
    {
        return Edit::Unchanged;
    } else {
        let (before, after) = marked.map_or((existing, ""), |marked| (marked.before, marked.after));
        with_body(before, body, after, Eol::detect(existing))
    };
    if updated.is_empty() {
        Edit::Remove
    } else {
        Edit::Replace(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remove(existing: &str) -> Option<String> {
        super::remove(existing.as_bytes()).map(|rest| String::from_utf8(rest).unwrap())
    }

    fn append(existing: &str, body: &str) -> String {
        upsert(existing, body, existing.len())
    }

    #[test]
    fn a_new_block_goes_where_asked_and_an_existing_one_stays_put() {
        for newline in ["\n", "\r\n"] {
            let first = format!("first{newline}");
            let user = format!("{first}second{newline}");
            let block = |body| format!("{BEGIN}{newline}{body}{newline}{END}{newline}");
            let inserted = upsert(&user, "a\n", first.len());
            assert_eq!(inserted, format!("{first}{}second{newline}", block("a")));
            assert_eq!(
                upsert(&inserted, "b\n", 0),
                format!("{first}{}second{newline}", block("b"))
            );
            assert_eq!(remove(&inserted), Some(user));
        }
        assert_eq!(upsert("#!", "a\n", 2), format!("#!\n{BEGIN}\na\n{END}\n"));
    }

    #[test]
    fn converging_edits_only_when_the_block_differs() {
        let held = format!("user\n{BEGIN}\n/a\n{END}\n");
        assert_eq!(converge(&held, "/a\n"), Edit::Unchanged);
        assert_eq!(
            converge(&held.replace('\n', "\r\n"), "/a\n"),
            Edit::Unchanged
        );
        assert_eq!(
            converge(&held, "/b\n"),
            Edit::Replace(format!("user\n{BEGIN}\n/b\n{END}\n"))
        );
        assert_eq!(converge(&held, ""), Edit::Replace("user\n".to_owned()));
        assert_eq!(converge("user\n", ""), Edit::Unchanged);
        let only = format!("{BEGIN}\n/a\n{END}\n");
        assert_eq!(converge(&only, ""), Edit::Remove);
        assert_eq!(
            converge(&format!("\r\n{only} "), ""),
            Edit::Replace("\r\n ".to_owned())
        );
        assert_eq!(converge("", "/a\n"), Edit::Replace(only));
    }

    #[test]
    fn inline_marker_text_is_preserved_and_does_not_hide_a_real_block() {
        for newline in ["\n", "\r\n"] {
            let user = format!("echo '{BEGIN}'{newline}keep this{newline}# example {END}{newline}");
            assert_eq!(extract_body(&user), None);
            assert_eq!(remove(&user), None);
            let installed = append(&user, "managed\n");
            assert!(installed.starts_with(&user));
            assert_eq!(remove(&installed), Some(user));
            assert_eq!(append(&installed, "managed\n"), installed);
        }
    }

    #[test]
    fn malformed_markers_are_preserved_without_repeated_appends() {
        for existing in [
            format!("{END}\nuser content\n{BEGIN}\n"),
            format!("{BEGIN}\nuser content\n"),
            format!("{END}\nuser content\n"),
            format!("{BEGIN} suffix\nuser content\n{END} suffix\n"),
        ] {
            assert_eq!(remove(&existing), None);
            let installed = append(&existing, "managed\n");
            assert_eq!(append(&installed, "managed\n"), installed);
            assert_eq!(remove(&installed), Some(existing));
        }
    }

    #[test]
    fn extraction_strips_only_the_opening_line_terminator() {
        for newline in ["\n", "\r\n"] {
            let existing = format!("{BEGIN}{newline}body{newline}{END}{newline}");
            assert_eq!(
                extract_body(&existing),
                Some(format!("body{newline}").as_str())
            );
        }
        assert_eq!(extract_body(&format!("{BEGIN}\n{END}")), Some(""));
        assert_eq!(extract_body(&format!("{END} {BEGIN}")), None);
    }

    #[test]
    fn split_preserves_unmatched_markers_before_the_complete_block() {
        let prefix = format!("{BEGIN}\r\nuser text\r\n");
        assert_eq!(split(&prefix), (prefix.as_str(), None));
        let existing = format!("{prefix}{BEGIN}\r\nrule\r\n{END}\r\nafter");
        assert_eq!(split(&existing), (prefix.as_str(), Some("rule\r\n")));
    }

    #[test]
    fn upsert_appends_when_no_markers_present() {
        let out = append("", "big.bin\n");
        assert_eq!(out, format!("{BEGIN}\nbig.bin\n{END}\n"));
    }

    #[test]
    fn upsert_preserves_content_around_markers() {
        let existing = format!("*.log\n{BEGIN}\nold.bin\n{END}\nkeep-me\n");
        let out = append(&existing, "new.bin\n");
        assert_eq!(out, format!("*.log\n{BEGIN}\nnew.bin\n{END}\nkeep-me\n"));
    }

    #[test]
    fn upsert_adds_newline_before_block_if_missing() {
        let out = append("*.log", "big.bin\n");
        assert_eq!(out, format!("*.log\n{BEGIN}\nbig.bin\n{END}\n"));
    }

    #[test]
    fn remove_drops_the_managed_block_only() {
        let existing = format!("#!/bin/sh\nsome-other-hook\n{BEGIN}\ngat hook x\n{END}\n");
        assert_eq!(
            remove(&existing).as_deref(),
            Some("#!/bin/sh\nsome-other-hook\n")
        );
    }

    #[test]
    fn remove_is_a_no_op_without_markers() {
        assert_eq!(remove("#!/bin/sh\nfoo\n"), None);
    }

    #[test]
    fn remove_leaves_nothing_when_block_was_the_only_content() {
        let existing = format!("{BEGIN}\ngat hook x\n{END}\n");
        assert_eq!(remove(&existing), Some(String::new()));
    }

    #[test]
    fn upsert_appends_using_crlf_when_existing_file_is_crlf() {
        let existing = "*.log\r\nkeep-me\r\n";
        let out = append(existing, "big.bin\n");
        assert_eq!(
            out,
            format!("*.log\r\nkeep-me\r\n{BEGIN}\r\nbig.bin\r\n{END}\r\n")
        );
    }

    #[test]
    fn upsert_replaces_in_place_preserving_crlf_around_the_block() {
        let existing = format!("*.log\r\n{BEGIN}\r\nold.bin\r\n{END}\r\nkeep-me\r\n");
        let out = append(&existing, "new.bin\n");
        assert_eq!(
            out,
            format!("*.log\r\n{BEGIN}\r\nnew.bin\r\n{END}\r\nkeep-me\r\n")
        );
    }

    #[test]
    fn upsert_on_crlf_file_without_trailing_newline_adds_matching_terminator() {
        let out = append("*.log\r\nno-final-newline", "big.bin\n");
        assert_eq!(
            out,
            format!("*.log\r\nno-final-newline\r\n{BEGIN}\r\nbig.bin\r\n{END}\r\n")
        );
    }

    #[test]
    fn upsert_never_introduces_a_bare_lf_line_into_a_crlf_file() {
        let existing = format!("*.log\r\n{BEGIN}\r\nold.bin\r\n{END}\r\nkeep-me\r\n");
        let out = append(&existing, "a.bin\nb.bin\n");
        for line in out.split("\r\n") {
            assert!(!line.contains('\n'), "line {line:?} has a bare LF");
        }
    }

    #[test]
    fn upsert_is_idempotent_on_a_crlf_file() {
        let once = append("*.log\r\n", "big.bin\n");
        assert_eq!(once, append(&once, "big.bin\n"));
    }

    #[test]
    fn remove_preserves_crlf_around_the_removed_block() {
        let existing =
            format!("#!/bin/sh\r\nsome-other-hook\r\n{BEGIN}\r\ngat hook x\r\n{END}\r\n");
        assert_eq!(
            remove(&existing).as_deref(),
            Some("#!/bin/sh\r\nsome-other-hook\r\n")
        );
    }

    #[test]
    fn remove_leaves_nothing_when_crlf_block_was_the_only_content() {
        let existing = format!("{BEGIN}\r\ngat hook x\r\n{END}\r\n");
        assert_eq!(remove(&existing), Some(String::new()));
    }
}
