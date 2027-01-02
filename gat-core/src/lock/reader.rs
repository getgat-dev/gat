//! Single-pass v1 decoding and complete single-file certification.
mod kernels;

use super::codec::PathOrder;
use super::{EntryBuffer, EntryRef, LockDomainError, MalformedRowReason, Result, VERSION};
use crate::lexical_path::{GatPath, GatPathRef};
use crate::oid::Oid;
use crate::selection::Selection;
use std::borrow::Cow;
use std::ops::Range;

#[derive(Debug)]
struct Row {
    // Logical byte offset in source followed by the decoded escape arena.
    // Each string fits in isize::MAX, so their offsets fit in usize.
    start: usize,
    len: usize,
    oid: Oid,
}

impl Row {
    fn path<'a>(&self, source: &'a str, arena: &'a str) -> &'a str {
        if let Some(offset) = self.start.checked_sub(source.len()) {
            &arena[offset..offset + self.len]
        } else {
            &source[self.start..self.start + self.len]
        }
    }

    fn append_to(&mut self, path: &str, paths: &mut String) {
        self.start = paths.len();
        paths.push_str(path);
    }
}

/// A single-file decoder that can release each block of complete lines
/// after retaining its paths and object IDs. Ordering, directory-prefix
/// checks and diagnostics span the entire file.
#[derive(Default)]
pub struct LockFileDecoder {
    rows: Vec<Row>,
    arena: String,
    order: PathOrder,
    header_seen: bool,
    // A selected read releases whole blocks. Keep their row count and
    // final decoded name for diagnostics and ordering across the boundary.
    released: usize,
    previous: String,
}

/// A retained document lends its ordinary paths directly. A transient
/// block must copy those paths before the caller reuses the buffer.
enum Input<'a> {
    Retained(&'a str),
    Block(&'a str),
}

impl LockFileDecoder {
    /// Append complete lines, starting with the version line in the first
    /// block. An error consumes the decoder so no partial view can escape.
    pub fn push(mut self, lines: &str) -> Result<Self> {
        if !lines.is_empty() {
            kernels::Kernel::selected().append(&mut self, Input::Block(lines))?;
        }
        Ok(self)
    }

    /// Certify the accumulated file and release the ordering state.
    pub fn finish(mut self) -> Result<ValidatedLockFile<'static>> {
        let mut paths = std::mem::take(&mut self.arena);
        paths.shrink_to_fit();
        self.rows.shrink_to_fit();
        self.into_file(Cow::Owned(paths))
    }

    fn check_complete(&self) -> Result<()> {
        if !self.header_seen {
            return Err(LockDomainError::Empty);
        }
        #[cfg(any(test, feature = "test-support"))]
        test_probes::record_file_validation_parse();
        Ok(())
    }

    fn into_file(self, source: Cow<'_, str>) -> Result<ValidatedLockFile<'_>> {
        self.check_complete()?;
        Ok(ValidatedLockFile {
            source,
            arena: self.arena,
            rows: self.rows,
        })
    }

    // Keep the row loop in the feature-enabled caller. Ordinary inline hints
    // leave this large body out of line and force a per-row SIMD call boundary.
    #[allow(clippy::inline_always)]
    #[inline(always)]
    fn append_with(
        &mut self,
        input: Input<'_>,
        row: impl Fn(&[u8; 64], &[u8]) -> Option<kernels::RowScan>,
    ) -> Result<()> {
        let (source, retained) = match input {
            Input::Retained(text) => (text, text),
            Input::Block(lines) => (lines, ""),
        };
        let body = if self.header_seen {
            source
        } else {
            self.header_seen = true;
            strip_header(source)?
        };
        let mut bytes = body.as_bytes();
        while !bytes.is_empty() {
            let line = self.released + self.rows.len() + 2;
            let malformed = |reason| LockDomainError::MalformedRow { line, reason };
            let Some((hash, [b'\t', rest @ ..])) = bytes.split_first_chunk::<64>() else {
                return Err(malformed(MalformedRowReason::InvalidSeparator));
            };
            let start = source.len() - rest.len();
            let Some(scan) = row(hash, rest) else {
                // Only the cold error path distinguishes digest errors from truncation.
                if crate::hex::decode::<32>(hash).is_none() {
                    return Err(LockDomainError::InvalidOid {
                        line,
                        // `lines` also drops a framing CR.
                        path: source[start..]
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .to_owned(),
                    });
                }
                return Err(malformed(MalformedRowReason::MissingLineFeed));
            };
            let field = &source[start..start + scan.terminator.start];
            let (path, offset) = if scan.specials.is_empty() && !retained.is_empty() {
                (field, start)
            } else {
                let start = self.arena.len();
                if scan.specials.is_empty() {
                    self.arena.push_str(field);
                } else {
                    decode_escaped(field, scan.specials, &mut self.arena).ok_or_else(|| {
                        LockDomainError::NonCanonicalPath {
                            line,
                            path: field.to_owned(),
                        }
                    })?;
                }
                (&self.arena[start..], retained.len() + start)
            };
            if scan.components_valid {
                // All backslashes have been decoded or rejected. Keep the
                // SIMD proof in sync with the canonical path grammar.
                debug_assert!(GatPathRef::parse_canonical(path).is_ok());
            } else {
                super::codec::validate_path(path, line)?;
            }
            let previous = match self.rows.last() {
                Some(row) => Some(row.path(retained, &self.arena)),
                None if self.released > 0 => Some(self.previous.as_str()),
                None => None,
            };
            if let Some(previous) = previous {
                self.order.check_next(previous, path, Some(line))?;
            }
            self.rows.push(Row {
                start: offset,
                len: path.len(),
                oid: Oid::from_bytes(scan.oid),
            });
            bytes = &rest[scan.terminator.end..];
        }
        Ok(())
    }
}

/// Validate a whole file while retaining only a prefix of its selected rows.
/// The working set beyond that prefix is bounded by the largest input block.
pub struct SelectedLockDecoder<'s> {
    decoder: LockFileDecoder,
    selection: &'s Selection,
    limit: usize,
    total: usize,
    batches: Vec<EntryBuffer>,
}

impl<'s> SelectedLockDecoder<'s> {
    /// With no limit, retain every matching row.
    #[must_use]
    pub fn new(selection: &'s Selection, limit: Option<usize>) -> Self {
        Self {
            decoder: LockFileDecoder::default(),
            selection,
            limit: limit.unwrap_or(usize::MAX),
            total: 0,
            batches: Vec::new(),
        }
    }

    /// Append complete lines, starting with the version in the first block.
    /// Any error discards the entire prefix, even after reaching the limit.
    pub fn push(mut self, lines: &str) -> Result<Self> {
        if lines.is_empty() {
            return Ok(self);
        }
        let decoder = &mut self.decoder;
        kernels::Kernel::selected().append(decoder, Input::Retained(lines))?;
        // Keep this view private. Borrow ordinary names just for selection,
        // then recycle both buffers for the next block.
        let mut block = ValidatedLockFile {
            source: Cow::Borrowed(lines),
            arena: std::mem::take(&mut decoder.arena),
            rows: std::mem::take(&mut decoder.rows),
        };
        if let Some(row) = block.rows.last() {
            block.path(row).clone_into(&mut decoder.previous);
        }
        decoder.released += block.len();

        let remaining = self.limit.saturating_sub(self.total);
        let batch = if self.selection.has_globs() {
            let mut selected = block.selected_entries(Some(self.selection));
            let batch: EntryBuffer = selected.by_ref().take(remaining).collect();
            self.total += batch.len() + selected.count();
            batch
        } else {
            let selected = block.scoped_entries(self.selection.scope_path());
            self.total += selected.len();
            selected.take(remaining).collect()
        };
        if !batch.is_empty() {
            self.batches.push(batch);
        }
        block.rows.clear();
        block.arena.clear();
        decoder.rows = block.rows;
        decoder.arena = block.arena;
        Ok(self)
    }

    /// Return the exact match count and the retained prefix in path order.
    pub fn finish(self) -> Result<(usize, Vec<EntryBuffer>)> {
        self.decoder.check_complete()?;
        Ok((self.total, self.batches))
    }
}

fn strip_header(source: &str) -> Result<&str> {
    if source.is_empty() {
        return Err(LockDomainError::Empty);
    }
    let unsupported = || {
        let version = |header: &str| header.strip_prefix("version ").map(str::to_owned);
        let header = source.lines().next().unwrap_or_default();
        match version(VERSION).zip(version(header)) {
            Some((expected, got)) => LockDomainError::UnsupportedVersion { expected, got },
            None => LockDomainError::MalformedRow {
                line: 1,
                reason: MalformedRowReason::MissingVersion,
            },
        }
    };
    let rest = source.strip_prefix(VERSION).ok_or_else(unsupported)?;
    Ok(
        match rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
        {
            Some(body) => body,
            // The version is right, so this is truncation, not another format.
            None if matches!(rest, "" | "\r") => {
                return Err(LockDomainError::MalformedRow {
                    line: 1,
                    reason: MalformedRowReason::MissingLineFeed,
                });
            }
            None => return Err(unsupported()),
        },
    )
}

/// A completely validated, strictly path-ordered lock file.
///
/// Paths borrow the source or a shared buffer of decoded names.
/// Construction validates every row and all single-file invariants before any
/// consumer can iterate. The view certifies no cross-file placement invariants.
#[derive(Debug)]
pub struct ValidatedLockFile<'a> {
    source: Cow<'a, str>,
    arena: String,
    rows: Vec<Row>,
}

impl<'a> ValidatedLockFile<'a> {
    /// Decode and certify the entire file, retaining borrowed ordinary paths.
    pub fn parse(source: &'a str) -> Result<Self> {
        kernels::Kernel::selected().decode(Cow::Borrowed(source))
    }

    /// Retain owned, coherently acquired text without copying its contents.
    pub fn from_owned(source: String) -> Result<ValidatedLockFile<'static>> {
        kernels::Kernel::selected().decode(Cow::Owned(source))
    }

    /// Retain just the decoded paths and IDs when multiple files stay live.
    pub fn parse_compact(source: &str) -> Result<ValidatedLockFile<'static>> {
        LockFileDecoder::default().push(source)?.finish()
    }

    /// Retain the selected rows independently of the source, with one shared
    /// buffer for their paths. With no selection, retain the entire file.
    #[must_use]
    pub fn into_compact(mut self, selection: Option<&Selection>) -> ValidatedLockFile<'static> {
        let range = self.scope_range(selection.and_then(Selection::scope_path));
        let mut rows = std::mem::take(&mut self.rows);
        let count = rows.len();
        rows.truncate(range.end);
        rows.drain(..range.start);
        if let Some(scope) = selection.filter(|s| s.has_globs()) {
            rows.retain(|row| scope.matches_str(self.path(row)));
        }

        // Many compact views can stay live at once, so none keeps slack.
        rows.shrink_to_fit();
        let mut paths;
        if rows.len() == count {
            // Escaped paths are already decoded in the arena.
            paths = std::mem::take(&mut self.arena);
            let borrowed = rows.iter().filter(|row| row.start < self.source.len());
            paths.reserve_exact(borrowed.map(|row| row.len).sum());
            for row in &mut rows {
                if let Some(offset) = row.start.checked_sub(self.source.len()) {
                    row.start = offset;
                } else {
                    let path = &self.source[row.start..row.start + row.len];
                    row.append_to(path, &mut paths);
                }
            }
        } else {
            // A partial view must discard unselected names.
            paths = String::with_capacity(rows.iter().map(|row| row.len).sum());
            for row in &mut rows {
                row.append_to(self.path(row), &mut paths);
            }
        }
        paths.shrink_to_fit();
        ValidatedLockFile {
            source: Cow::Owned(paths),
            arena: String::new(),
            rows,
        }
    }

    fn path(&self, row: &Row) -> &str {
        row.path(&self.source, &self.arena)
    }

    fn entry(&self, row: &Row) -> EntryRef<'_> {
        EntryRef {
            path: GatPathRef::from_validated(self.path(row)),
            oid: row.oid,
        }
    }

    /// Number of certified rows retained in this view.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.rows.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Borrow the certified entries, including their decoded object IDs.
    pub fn entries(
        &self,
    ) -> impl ExactSizeIterator<Item = EntryRef<'_>> + DoubleEndedIterator + '_ {
        self.scoped_entries(None)
    }

    fn search(&self, path: &str) -> std::result::Result<usize, usize> {
        self.rows.binary_search_by(|row| self.path(row).cmp(path))
    }

    // A certified file cannot contain both a path and its descendants.
    fn scope_range(&self, scope: Option<&GatPath>) -> Range<usize> {
        let Some(scope) = scope else {
            return 0..self.len();
        };
        let prefix = scope.as_str();
        let start = match self.search(prefix) {
            Ok(index) => return index..index + 1,
            Err(index) => index,
        };

        // Skip siblings such as a.png that sort between a and a/child.
        let start = start
            + self.rows[start..].partition_point(|row| {
                self.path(row)
                    .strip_prefix(prefix)
                    .is_some_and(|suffix| suffix < "/")
            });
        let count = self.rows[start..]
            .partition_point(|row| super::codec::is_directory_prefix(prefix, self.path(row)));
        start..start + count
    }

    /// Borrow the named file or all its descendants, before any glob
    /// matching. A root scope yields the entire certified file.
    pub fn scoped_entries(
        &self,
        scope: Option<&GatPath>,
    ) -> impl ExactSizeIterator<Item = EntryRef<'_>> + DoubleEndedIterator {
        self.rows[self.scope_range(scope)]
            .iter()
            .map(|row| self.entry(row))
    }

    /// Borrow selected entries in path order after complete validation.
    pub fn selected_entries(
        &self,
        selection: Option<&Selection>,
    ) -> impl DoubleEndedIterator<Item = EntryRef<'_>> {
        let filter = selection.filter(|s| s.has_globs());
        self.scoped_entries(selection.and_then(Selection::scope_path))
            .filter(move |entry| filter.is_none_or(|s| s.matches_str(entry.path.as_str())))
    }

    /// Iterate borrowed paths with their object IDs by value.
    #[must_use = "consume the iterator to visit the validated rows"]
    pub fn rows(
        &self,
    ) -> impl ExactSizeIterator<Item = (GatPathRef<'_>, Oid)> + DoubleEndedIterator + '_ {
        self.entries().map(|entry| (entry.path, entry.oid))
    }

    /// Iterate OIDs in row order, including duplicates, without resolving paths.
    #[must_use = "consume the iterator to visit the validated OIDs"]
    pub fn oids(&self) -> impl ExactSizeIterator<Item = Oid> + '_ {
        self.rows.iter().map(|row| row.oid)
    }

    /// Yield the same IDs as [`Self::oids`] without retaining the source or
    /// the decoded paths.
    pub fn into_oids(self) -> impl ExactSizeIterator<Item = Oid> + use<> {
        self.rows.into_iter().map(|row| row.oid)
    }

    /// Find an exact decoded path in logarithmic time after complete certification.
    #[must_use]
    pub fn find(&self, path: &str) -> Option<EntryRef<'_>> {
        let index = self.search(path).ok()?;
        Some(self.entry(&self.rows[index]))
    }
}

// The scan located the first special byte. Search only up to the supplied
// bound, copying the plain prefix and suffix directly into the arena.
fn decode_escaped(field: &str, specials: Range<usize>, arena: &mut String) -> Option<()> {
    let bytes = field.as_bytes();
    let mut start = 0;
    let mut next = Some(specials.start);
    while let Some(at) = next {
        // A raw control, a truncated escape or a value above 0x1f is invalid.
        // So is NUL, which no path can contain.
        let [b'\\', b'x', high @ (b'0' | b'1'), low, ..] = bytes[at..] else {
            return None;
        };
        let value = crate::hex::decode_pair(high, low).filter(|&value| value != 0)?;
        if start != at {
            arena.push_str(&field[start..at]);
        }
        arena.push(char::from(value));
        start = at + 4;
        next = (start..specials.end).find(|&i| matches!(bytes[i], 0..=31 | b'\\'));
    }
    arena.push_str(&field[start..]);
    Some(())
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_probes {
    use std::cell::Cell;
    thread_local! {
        static FILE_VALIDATIONS: Cell<usize> = const { Cell::new(0) };
        static OWNED_ENTRIES: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn record_owned_entry() {
        OWNED_ENTRIES.with(|n| n.set(n.get() + 1));
    }

    pub fn owned_entries() -> usize {
        OWNED_ENTRIES.with(Cell::get)
    }

    pub(super) fn record_file_validation_parse() {
        FILE_VALIDATIONS.with(|n| n.set(n.get() + 1));
    }
    pub fn file_validation_parses() -> usize {
        FILE_VALIDATIONS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexical_path::GatPath;
    use crate::lock::{Entry, Lock};

    fn document(paths: &[&str]) -> String {
        let mut text = format!("{VERSION}\n");
        for path in paths {
            use std::fmt::Write;
            writeln!(text, "{}\t{path}", "a".repeat(64)).unwrap();
        }
        text
    }

    #[test]
    fn block_decoding_preserves_paths_and_order_across_every_line_break() {
        let text = document(&["a", "a.txt", "a0", r"dir/a\x09b", "dir/é", "終"])
            .replace("a.txt\n", "a.txt\r\n");
        let expected = ValidatedLockFile::parse(&text).unwrap();
        for split in text.match_indices('\n').map(|(i, _)| i + 1) {
            let (left, right) = text.split_at(split);
            let view = LockFileDecoder::default()
                .push(left)
                .unwrap()
                .push(right)
                .unwrap()
                .finish()
                .unwrap();
            assert!(view.entries().eq(expected.entries()));
            assert_eq!(view.find("dir/a\tb"), expected.find("dir/a\tb"));
            let dir = GatPath::parse_canonical("dir").unwrap();
            assert!(
                view.scoped_entries(Some(&dir))
                    .eq(expected.scoped_entries(Some(&dir)))
            );
            assert!(view.arena.is_empty());
        }
    }

    #[test]
    fn block_errors_match_a_single_read_including_nonadjacent_conflicts() {
        let selection = Selection::from_scope_patterns(
            crate::lexical_path::GatSubpath::parse_canonical("outside").unwrap(),
            Vec::new(),
            Vec::new(),
        );
        for text in [
            String::new(),
            document(&["a", "a-", "a.txt", "a/child"]),
            document(&[r"a\x09", r"a\x09"]),
            document(&["z", "z"]),
            document(&["z", "a"]),
            document(&["a", r"b\x00"]),
            document(&["a", "b"]).trim_end().to_owned(),
            format!("{}{}\tc\n", document(&["a", "b"]), "x".repeat(64)),
            format!("{}invalid\n", document(&["a", "b"])),
        ] {
            let expected = ValidatedLockFile::parse(&text).unwrap_err();
            let error = text
                .split_inclusive('\n')
                .try_fold(LockFileDecoder::default(), LockFileDecoder::push)
                .and_then(LockFileDecoder::finish)
                .unwrap_err();
            assert_eq!(error, expected);
            for (scope, limit) in [(&selection, Some(0)), (&Selection::root(), Some(1))] {
                let decoder = SelectedLockDecoder::new(scope, limit);
                let error = text
                    .split_inclusive('\n')
                    .try_fold(decoder, SelectedLockDecoder::push)
                    .and_then(SelectedLockDecoder::finish)
                    .unwrap_err();
                assert_eq!(error, expected);
            }
        }
    }

    #[test]
    fn selected_blocks_count_every_match_and_retain_only_the_prefix() {
        use crate::globs::GatGlobPattern;
        use crate::lexical_path::GatSubpath;

        let text = document(&[
            "d.old",
            r"d/\x09.log",
            "d/a.bin",
            "d/b.log",
            "d/é.log",
            "d0",
        ]);
        let full = ValidatedLockFile::parse(&text).unwrap();
        let scoped = |include| {
            Selection::from_scope_patterns(
                GatSubpath::parse_canonical("d").unwrap(),
                include,
                vec![],
            )
        };
        for selection in [
            Selection::root(),
            scoped(vec![]),
            scoped(vec![GatGlobPattern::parse("*.log").unwrap()]),
        ] {
            let expected: Vec<_> = full
                .entries()
                .filter(|entry| selection.matches_str(entry.path.as_str()))
                .collect();
            for limit in [None, Some(0), Some(1), Some(2)] {
                let keep = limit.unwrap_or(expected.len()).min(expected.len());
                for split in text.match_indices('\n').map(|(i, _)| i + 1) {
                    let (left, right) = text.split_at(split);
                    let (total, batches) = SelectedLockDecoder::new(&selection, limit)
                        .push(left)
                        .unwrap()
                        .push(right)
                        .unwrap()
                        .finish()
                        .unwrap();
                    assert_eq!(total, expected.len());
                    let prefix: Vec<_> = batches.iter().flat_map(EntryBuffer::entries).collect();
                    assert_eq!(prefix, expected[..keep]);
                }
            }
        }
    }

    #[test]
    fn canonical_grammar_rejects_alternative_spellings() {
        for path in [
            "", "/a", "a/", "a//b", "a/./b", "a/../b", r"a\t", r"a\x2f", r"a\x1F", r"a\x0",
            r"a\x00", r"a\u0000", r"a\\b", "a\tb", "a\rb",
        ] {
            assert!(
                ValidatedLockFile::parse(&document(&[path])).is_err(),
                "{path:?}"
            );
        }
        let valid = document(&["a"]);
        for bytes in [
            valid.trim_end().to_owned(),
            valid.clone() + "\n",
            format!("{VERSION}\n\"a\"\tblake3:{}\n", "a".repeat(64)),
        ] {
            assert!(ValidatedLockFile::parse(&bytes).is_err(), "{bytes:?}");
        }
        for pos in 0..valid.len() {
            if pos != VERSION.len() + 1 {
                assert!(
                    ValidatedLockFile::parse(&valid[..pos]).is_err(),
                    "truncation {pos}"
                );
            }
        }
        assert!(
            ValidatedLockFile::parse(&format!("{VERSION}\n"))
                .unwrap()
                .rows()
                .next()
                .is_none()
        );
    }

    /// The header names this build's version, so a missing terminator is
    /// corruption; upgrading Gat would not help.
    #[test]
    fn a_truncated_version_line_is_malformed_not_unsupported() {
        for ending in ["", "\r"] {
            assert!(matches!(
                ValidatedLockFile::parse(&format!("{VERSION}{ending}")),
                Err(LockDomainError::MalformedRow {
                    line: 1,
                    reason: MalformedRowReason::MissingLineFeed,
                })
            ));
        }
        for header in [
            format!("{VERSION}x\n"),
            format!("{VERSION}\rx\n"),
            VERSION[..VERSION.len() - 1].to_owned(),
        ] {
            assert!(matches!(
                ValidatedLockFile::parse(&header),
                Err(LockDomainError::UnsupportedVersion { .. })
            ));
        }
    }

    /// Another format needs another Gat, but text that names no version, such
    /// as a conflict marker, needs the lock restored.
    #[test]
    fn a_first_line_without_a_version_is_malformed_not_unsupported() {
        for header in ["<<<<<<< HEAD\n", "\n", "versions\n"] {
            assert_eq!(
                ValidatedLockFile::parse(&format!("{header}{VERSION}\n")).unwrap_err(),
                LockDomainError::MalformedRow {
                    line: 1,
                    reason: MalformedRowReason::MissingVersion,
                }
            );
        }
        assert_eq!(
            ValidatedLockFile::parse("version https://getgat.dev/spec/lock-v2\n").unwrap_err(),
            LockDomainError::UnsupportedVersion {
                expected: "https://getgat.dev/spec/lock-v1".into(),
                got: "https://getgat.dev/spec/lock-v2".into(),
            }
        );
    }

    #[test]
    fn compact_views_keep_no_slack() {
        let names: Vec<_> = (100..200).map(|n| format!("dir/{n}")).collect();
        let mut paths: Vec<_> = names.iter().map(String::as_str).collect();
        paths.push(r"dir/x\x09");
        let text = document(&paths);
        let scope = Selection::from_scope_patterns(
            crate::lexical_path::GatSubpath::parse_canonical("dir/150").unwrap(),
            Vec::new(),
            Vec::new(),
        );
        for selection in [None, Some(&scope)] {
            let view = ValidatedLockFile::parse(&text)
                .unwrap()
                .into_compact(selection);
            assert_eq!(view.rows.capacity(), view.rows.len());
            assert!(matches!(&view.source, Cow::Owned(paths) if paths.capacity() == paths.len()));
        }
    }

    #[test]
    fn lf_crlf_and_mixed_endings_share_semantics_at_every_scan_boundary() {
        for len in 1..100 {
            for path in [
                "x".repeat(len),
                "x".repeat(len) + r"\x0d",
                "x".repeat(len) + r"\x09tail",
            ] {
                let lf = document(&[&path, "z"]);
                let crlf = lf.replace('\n', "\r\n");
                let mixed = lf.replacen('\n', "\r\n", 2);
                let expected = Lock::parse(&lf).unwrap();
                for input in [&crlf, &mixed] {
                    let scalar = kernels::Kernel::scalar()
                        .decode(Cow::Borrowed(input))
                        .unwrap();
                    let selected = ValidatedLockFile::parse(input).unwrap();
                    assert_eq!(
                        scalar.rows().collect::<Vec<_>>(),
                        selected.rows().collect::<Vec<_>>()
                    );
                    assert_eq!(Lock::parse(input).unwrap(), expected);
                    assert_eq!(Lock::parse(input).unwrap().to_string(), lf);
                }
                let bare_cr = document(&[&("x".repeat(len) + "\rinside")]);
                let double_cr = document(&[&("x".repeat(len) + "\r\r")]);
                assert!(ValidatedLockFile::parse(&bare_cr).is_err());
                assert!(ValidatedLockFile::parse(&double_cr).is_err());
            }
        }
        assert!(
            ValidatedLockFile::parse(&format!("{VERSION}\r\n"))
                .unwrap()
                .rows()
                .next()
                .is_none()
        );
        assert!(ValidatedLockFile::parse(&format!("{VERSION}\r")).is_err());
    }

    #[test]
    fn complete_compaction_reuses_decoded_escapes() {
        let text = document(&[r"one\x09", r"two\x0a"]);
        let view = ValidatedLockFile::parse(&text).unwrap();
        let storage = view.arena.as_ptr();
        let compact = view.into_compact(None);
        assert_eq!(compact.source.as_ptr(), storage);
        assert!(
            compact
                .entries()
                .map(|entry| entry.path.as_str())
                .eq(["one\t", "two\n"])
        );
    }

    #[test]
    fn scoped_iteration_and_compaction_match_a_full_scan_in_decoded_order() {
        use crate::globs::GatGlobPattern;
        use crate::lexical_path::GatSubpath;

        let text = document(&[
            "a",
            "d!",
            "d.old",
            r"d/\x09é",
            "d/a.bin",
            "d/b.bin",
            "d0",
            "data",
            "é/a",
        ]);
        let view = ValidatedLockFile::parse(&text).unwrap();
        let scoped = |name| GatSubpath::parse_canonical(name).unwrap();
        let filtered = Selection::from_scope_patterns(
            scoped("d"),
            vec![GatGlobPattern::parse("*.bin").unwrap()],
            vec![GatGlobPattern::parse("b.bin").unwrap()],
        );
        let selections = [".", "a", "d", "d/\té", "data", "missing", "é"]
            .map(|name| Selection::from_scope_patterns(scoped(name), Vec::new(), Vec::new()));
        for selection in selections.iter().chain([&filtered]) {
            let expected = || {
                view.entries()
                    .filter(|entry| selection.matches_str(entry.path.as_str()))
            };
            assert!(view.selected_entries(Some(selection)).eq(expected()));
            let compact = ValidatedLockFile::parse(&text)
                .unwrap()
                .into_compact(Some(selection));
            assert!(compact.entries().eq(expected()));
        }
    }

    #[test]
    fn compact_selection_discards_unmatched_source_and_decoded_paths() {
        let text = document(&[r"ignored/\x09", "ignored/a", r"keep/\x09é", "keep/a"]);
        let selection = Selection::from_scope_patterns(
            crate::lexical_path::GatSubpath::parse_canonical("keep").unwrap(),
            Vec::new(),
            Vec::new(),
        );
        let selected = ValidatedLockFile::parse(&text)
            .unwrap()
            .into_compact(Some(&selection));
        let paths = selected.entries().map(|entry| entry.path.as_str());
        assert!(paths.eq(["keep/\té", "keep/a"]));
        assert_eq!(
            selected.source.len() + selected.arena.len(),
            "keep/\té".len() + "keep/a".len()
        );
        assert_eq!(
            selected.find("keep/\té").unwrap().oid,
            Oid::from_bytes([0xaa; 32])
        );
        assert_eq!(selected.find("ignored/\t"), None);
    }

    #[test]
    fn all_controls_and_unicode_roundtrip_through_shared_arena() {
        let mut paths = vec![
            "C:foo".to_owned(),
            " leading and trailing ".to_owned(),
            "a\"quote".to_owned(),
            "controls/\u{1}\té\r\n".to_owned(),
            "日本語/é\u{7f}\u{2028}".to_owned(),
        ];
        paths.extend((1..32).map(|n| format!("control/{}file", char::from(n))));
        let lock = Lock {
            entries: paths
                .iter()
                .map(|p| Entry {
                    path: GatPath::parse_canonical(p).unwrap(),
                    oid: Oid::from_bytes([19; 32]),
                })
                .collect(),
        };
        let text = lock.to_string();
        let view = ValidatedLockFile::parse(&text).unwrap();
        paths.sort_unstable();
        assert_eq!(
            view.rows().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            paths
        );
        for row in &view.rows {
            let path = view.path(row);
            let escaped = path.bytes().any(|b| b < 32);
            assert_eq!(row.start >= text.len(), escaped);
            assert_eq!(view.find(path).unwrap().path.as_str(), path);
            if !escaped {
                assert_eq!(path.as_ptr(), text[row.start..].as_ptr());
            }
        }
        let owned = ValidatedLockFile::from_owned(text.clone()).unwrap();
        assert_eq!(
            owned.rows().collect::<Vec<_>>(),
            view.rows().collect::<Vec<_>>()
        );
        let compact = ValidatedLockFile::parse_compact(&text).unwrap();
        assert!(compact.entries().eq(view.entries()));
        for entry in view.entries() {
            assert_eq!(compact.find(entry.path.as_str()), Some(entry));
        }
        let materialized = Lock::parse(&text).unwrap();
        assert!(
            view.rows().eq(materialized
                .entries
                .iter()
                .map(|entry| (entry.path.as_borrowed(), entry.oid)))
        );
    }

    // Row-level kernel equivalence (every digest byte, every special position,
    // alignment, page-bounded tails) lives in `kernels::tests`; this covers
    // the document loop on top of each backend.
    #[test]
    fn scalar_and_selected_kernels_decode_documents_identically() {
        for len in 1..100 {
            let text = document(&[&"x".repeat(len), &("y".repeat(len) + r"\x0d")]);
            let scalar = kernels::Kernel::scalar()
                .decode(Cow::Borrowed(&text))
                .unwrap();
            let selected = ValidatedLockFile::parse(&text).unwrap();
            assert_eq!(
                scalar.rows().collect::<Vec<_>>(),
                selected.rows().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn invalid_digest_reports_the_path_without_framing() {
        for ending in ["\n", "\r\n"] {
            let text = format!("{VERSION}{ending}{}g\tdir/file{ending}", "a".repeat(63));
            for kernel in [kernels::Kernel::scalar(), kernels::Kernel::selected()] {
                let Err(LockDomainError::InvalidOid { line, path }) =
                    kernel.decode(Cow::Borrowed(&text))
                else {
                    panic!("expected an invalid digest in {text:?}");
                };
                assert_eq!(line, 2);
                assert_eq!(path, "dir/file");
            }
        }
    }
}
