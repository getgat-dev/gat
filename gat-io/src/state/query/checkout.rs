//! One path-ordered scan of the checkout ledger. Validation and copy
//! discovery stream a snapshot. Trusted sync and previews can suspend the
//! scan between pages without keeping a statement or row alive.

use super::{DesiredQuery, ExcludedRanges, LexicalRange, lexical_prefix_upper};
use crate::state::{
    Connection, MaterializedRow, Result, StateResultExt, StateStore, StateStoreError, decode_oid,
    decode_path, materialized::prior_identity, optional_blob_column, spelling::SpellingBounds,
    text_column,
};
use crate::worktree::{DirectoryScan, FileIdentity, WorktreeSource};
use gat_core::lock::Entry;
use gat_core::selection::Selection;
use std::collections::VecDeque;
use std::ops::ControlFlow;

pub(super) const BLOCK: usize = 32;

/// A populated leaf delays the next probe. Only a directory we actually
/// listed can remain cached across that delay.
#[derive(Default)]
struct DirectoryHint {
    listing: Option<DirectoryListing>,
    retry_after: usize,
}

struct DirectoryListing {
    prefix: String,
    children: Children,
}

enum Children {
    Reading(DirectoryScan),
    Listed(SpellingBounds),
    Unavailable,
}

impl DirectoryHint {
    /// A sparse listing can justify an immediate seek. After an inconclusive
    /// sample, leave a full verification window between probes. Trying the
    /// following block avoids sampling the same offset in every window.
    fn seek(&mut self, source: &WorktreeSource, path: &str, visited: usize) -> Option<String> {
        if let Some(listing) = &mut self.listing
            && let Some(relative) = path.strip_prefix(&listing.prefix)
        {
            if visited > self.retry_after && matches!(listing.children, Children::Reading(_)) {
                listing.advance();
                self.retry_after = listing.retry_after(visited);
            }
            let next = listing.skip(relative);
            if next.is_some() || !relative.contains('/') {
                return next;
            }
        }
        if visited <= self.retry_after {
            return None;
        }
        self.retry_after = visited.saturating_add(crate::VERIFY_WINDOW);
        let probe = source.probe_directory(path)?;
        if self
            .listing
            .as_ref()
            .is_none_or(|listing| listing.prefix != probe.prefix)
        {
            let mut listing = DirectoryListing {
                prefix: probe.prefix.to_owned(),
                children: probe
                    .children()
                    .map_or(Children::Unavailable, Children::Reading),
            };
            listing.advance();
            self.listing = Some(listing);
        }
        let listing = self.listing.as_ref()?;
        self.retry_after = listing.retry_after(visited);
        // Even when the listing is incomplete, confinement may have
        // proved that this one subtree is absent.
        listing
            .skip(&path[probe.prefix.len()..])
            .or_else(|| probe.missing.and_then(lexical_prefix_upper))
    }
}

impl DirectoryListing {
    const fn retry_after(&self, visited: usize) -> usize {
        match self.children {
            Children::Listed(_) => 0,
            Children::Unavailable | Children::Reading(_) => {
                visited.saturating_add(crate::VERIFY_WINDOW)
            }
        }
    }

    fn advance(&mut self) {
        if let Children::Reading(scan) = &mut self.children {
            match scan.advance() {
                Some(ControlFlow::Continue(())) => {}
                Some(ControlFlow::Break(keys)) => {
                    self.children = Children::Listed(SpellingBounds::from_keys(keys));
                }
                None => self.children = Children::Unavailable,
            }
        }
    }

    fn skip(&self, relative: &str) -> Option<String> {
        let Children::Listed(children) = &self.children else {
            return None;
        };
        if children.is_empty() {
            return lexical_prefix_upper(&self.prefix);
        }
        let child = relative.split('/').next()?;
        let next = children.skip_prefix(child)?;
        Some(format!("{}{next}", self.prefix))
    }
}

/// An opaque group of neighbouring ledger rows. Only the storage cursor
/// knows about filtered paths and seeks between successive selected names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryBlock(usize);

/// Borrow the path only when selection or the visitor needs it. Sparse
/// searches can rule out most content IDs without decoding a name.
pub(super) struct SelectedRow<'a> {
    pub(super) row: &'a rusqlite::Row<'a>,
    pub(super) block: RecoveryBlock,
    name: Option<&'a str>,
}

impl<'a> SelectedRow<'a> {
    pub(super) fn name(&mut self) -> Result<&'a str> {
        if let Some(name) = self.name {
            return Ok(name);
        }
        let name = text_column(self.row, 0).state_context("reading checkout path")?;
        self.name = Some(name);
        Ok(name)
    }
}

/// Desired and prior identities from the same ledger row.
pub enum CheckoutRow {
    Desired {
        entry: Entry,
        prior: Option<MaterializedRow>,
        block: RecoveryBlock,
    },
    Removed(MaterializedRow),
}

impl StateStore {
    /// Stream one refreshed checkout, including retired paths, in primary
    /// key order. Apply the predicate before decoding identities or proofs.
    pub fn visit_checkout<E>(
        &self,
        selection: &Selection,
        mut visit: impl FnMut(CheckoutRow) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError>,
    {
        self.walk_selection(selection, None, |item| {
            let path = decode_path(item.name()?.to_owned(), "checkout path")?;
            let row = item.row;
            let prior = prior_identity(row, &path)?;
            let desired =
                optional_blob_column(row, 1).state_context("reading checkout content ID")?;
            let materialized = |path, identity: FileIdentity| MaterializedRow {
                path,
                oid: identity.oid,
                proof: identity.proof,
            };
            if let Some(bytes) = desired {
                let oid = decode_oid(bytes, &path, "desired-state row")?;
                let prior = prior.map(|identity| materialized(path.clone(), identity));
                visit(CheckoutRow::Desired {
                    entry: Entry { path, oid },
                    prior,
                    block: item.block,
                })
            } else if let Some(identity) = prior {
                visit(CheckoutRow::Removed(materialized(path, identity)))
            } else {
                Ok(())
            }
        })
    }

    pub(super) fn walk_selection<E>(
        &self,
        selection: &Selection,
        source: Option<&WorktreeSource>,
        mut visit: impl FnMut(&mut SelectedRow<'_>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError>,
    {
        // Copy discovery only needs prior identities for the candidates
        // that will actually be read.
        let sql = if source.is_some() {
            ordered_range_sql!("path, desired_oid")
        } else {
            ordered_range_sql!("path, desired_oid, materialized_oid, materialized_proof")
        };
        CheckoutScan::new(DesiredQuery::for_selection(selection)).visit(
            &self.conn,
            sql,
            source,
            |item| {
                visit(item)?;
                Ok(ControlFlow::Continue(()))
            },
        )
    }
}

pub(in crate::state) struct CheckoutScan<'a> {
    ranges: VecDeque<LexicalRange>,
    excluded: ExcludedRanges,
    residual: Option<&'a Selection>,
}

impl<'a> CheckoutScan<'a> {
    pub(in crate::state) fn new(query: DesiredQuery<'a>) -> Self {
        Self {
            ranges: query.span.into_ranges().into(),
            excluded: query.residual.map(ExcludedRanges::new).unwrap_or_default(),
            residual: query.residual,
        }
    }

    /// The caller can safely change the dirty index between pages.
    pub(in crate::state) fn read<T>(
        &mut self,
        conn: &Connection,
        sql: (&str, &str),
        limit: usize,
        decode: impl Fn(&rusqlite::Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut page = Vec::new();
        self.visit(conn, sql, None, |item| -> Result<_> {
            page.push(decode(item.row)?);
            Ok(if page.len() == limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        Ok(page)
    }

    /// Count physical rows before filtering. Every seek starts a fresh
    /// block, so rereading an eligible range costs at most BLOCK rows even
    /// with sparse includes, exclusions or long runs of retired paths.
    fn visit<E>(
        &mut self,
        conn: &Connection,
        (unbounded, bounded): (&str, &str),
        source: Option<&WorktreeSource>,
        mut visit: impl FnMut(&mut SelectedRow<'_>) -> std::result::Result<ControlFlow<()>, E>,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError>,
    {
        let mut directory = DirectoryHint::default();
        let mut ordinal = 0usize;
        let mut visited = 0usize;
        while let Some(range) = self.ranges.front_mut() {
            let mut statement = conn
                .prepare_cached(if range.upper.is_some() {
                    bounded
                } else {
                    unbounded
                })
                .state_context("preparing checkout scan")?;
            'seek: loop {
                ordinal = ordinal.next_multiple_of(BLOCK);
                let mut rows = match &range.upper {
                    Some(end) => statement.query((&range.lower, end)),
                    None => statement.query([&range.lower]),
                }
                .state_context("starting checkout scan")?;
                while let Some(row) = rows.next().state_context("reading checkout row")? {
                    #[cfg(any(test, feature = "test-support"))]
                    super::test_support::record_candidate_row_visited();
                    let mut item = SelectedRow {
                        row,
                        block: RecoveryBlock(ordinal / BLOCK),
                        name: None,
                    };
                    if self.residual.is_some()
                        && let Some(end) = self.excluded.skip(item.name()?)
                    {
                        end.clone_into(&mut range.lower);
                        continue 'seek;
                    }
                    if let Some(source) = source {
                        if visited.is_multiple_of(1024) && source.is_cancelled() {
                            return Ok(());
                        }
                        visited += 1;
                        if visited > BLOCK
                            && ordinal.is_multiple_of(BLOCK)
                            && let Some(next) = directory.seek(source, item.name()?, visited)
                        {
                            range.lower = next;
                            continue 'seek;
                        }
                    }
                    ordinal += 1;
                    if let Some(filter) = self.residual
                        && !filter.matches_str(item.name()?)
                    {
                        continue;
                    }
                    if visit(&mut item)?.is_break() {
                        range.resume_after(item.name()?);
                        if range.upper.as_ref() == Some(&range.lower) {
                            self.ranges.pop_front();
                        }
                        return Ok(());
                    }
                }
                break;
            }
            self.ranges.pop_front();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_populated_leaf_does_not_disable_seeks_in_the_same_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        std::fs::write(tmp.path().join("a"), []).unwrap();
        let mut hint = DirectoryHint::default();
        assert_eq!(hint.seek(&source, "a", BLOCK), None);
        assert_eq!(hint.seek(&source, "b", 2 * BLOCK), None);
        let later = 2 * BLOCK + crate::VERIFY_WINDOW;
        assert_eq!(hint.seek(&source, "c", later), Some("d".to_owned()));
    }

    #[test]
    fn a_complete_child_name_does_not_match_every_longer_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        std::fs::write(tmp.path().join("f"), []).unwrap();
        std::fs::write(tmp.path().join("f9"), []).unwrap();
        let mut hint = DirectoryHint::default();
        assert_eq!(
            hint.seek(&source, "f000012.bin", BLOCK),
            Some("f1".to_owned())
        );
        assert_eq!(
            hint.seek(&source, "F8/data", BLOCK + 1),
            Some("F9".to_owned())
        );
        assert_eq!(hint.seek(&source, "F9", BLOCK + 2), None);
        assert_eq!(hint.seek(&source, "f", BLOCK + 3), None);
    }

    #[test]
    fn unicode_seeks_skip_missing_siblings_but_preserve_a_late_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        std::fs::write(tmp.path().join("模型-9000.bin"), []).unwrap();
        let mut hint = DirectoryHint::default();
        assert_eq!(
            hint.seek(&source, "模型-0000.bin", BLOCK),
            Some("模型-1".into())
        );
        assert_eq!(
            hint.seek(&source, "模型-8000/x", BLOCK + 1),
            Some("模型-9".into())
        );
        assert_eq!(hint.seek(&source, "模型-9000.bin", BLOCK + 2), None);
        for path in ["échantillon-0000.bin", "資料-0000/x"] {
            let next = hint.seek(&source, path, BLOCK + 3).unwrap();
            assert!(next.as_str() > path.replace("0000", "9999").as_str());
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_neighbors_do_not_discard_a_complete_directory_listing() {
        use std::os::unix::ffi::OsStrExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        let opaque = std::ffi::OsStr::from_bytes(b"other-\xff");
        std::fs::write(tmp.path().join(opaque), []).unwrap();
        std::fs::write(tmp.path().join("last"), []).unwrap();
        let mut hint = DirectoryHint::default();
        assert_eq!(hint.seek(&source, "a0000", BLOCK), Some("b".into()));
        assert_eq!(hint.seek(&source, "last", BLOCK + 1), None);
    }

    #[test]
    fn a_wide_sparse_directory_can_rule_out_many_missing_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        for i in 0..150 {
            std::fs::write(tmp.path().join(format!("note-{i}")), []).unwrap();
        }
        std::fs::create_dir(tmp.path().join("z")).unwrap();
        std::fs::write(tmp.path().join("z/last"), []).unwrap();
        let mut hint = DirectoryHint::default();
        let mut seek = |path, visited| hint.seek(&source, path, visited);
        assert_eq!(seek("d0000/file", BLOCK), Some("e".to_owned()));
        assert_eq!(seek("f0000", BLOCK + 1), Some("g".to_owned()));
        assert_eq!(seek("z/last", BLOCK + 2), None);
    }

    #[test]
    fn a_wide_listing_resumes_in_the_same_directory_and_preserves_possible_owners() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        // The first sample cannot establish absence until the walk ends.
        // Distinct four-digit names force the listing down to two-byte
        // prefixes, including a split inside the first UTF-8 character.
        for i in 0..crate::VERIFY_WINDOW {
            std::fs::write(tmp.path().join(format!("{i:04}.tmp")), []).unwrap();
        }
        for name in ["Straße", "数据集", "🔵.png"] {
            std::fs::write(tmp.path().join(name), []).unwrap();
        }
        let mut hint = DirectoryHint::default();
        assert_eq!(hint.seek(&source, "a", BLOCK), None);
        assert_eq!(hint.seek(&source, "b", BLOCK + 1), None);
        let after = BLOCK + crate::VERIFY_WINDOW + 1;
        assert_eq!(hint.seek(&source, "c", after), Some("d".to_owned()));
        for name in ["1234.tmp", "STRASSE", "数据集", "🔵.png"] {
            assert_eq!(hint.seek(&source, name, after + 1), None);
        }
        assert_eq!(
            hint.seek(&source, "其他", after + 2),
            lexical_prefix_upper("其")
        );
    }

    #[test]
    fn an_incomplete_listing_only_skips_the_confirmed_subtree_and_throttles_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        // A failed listing cannot establish the absence of a sibling.
        let mut hint = DirectoryHint {
            listing: Some(DirectoryListing {
                prefix: String::new(),
                children: Children::Unavailable,
            }),
            ..DirectoryHint::default()
        };
        assert_eq!(hint.seek(&source, "a/b", BLOCK), lexical_prefix_upper("a/"));
        assert_eq!(hint.seek(&source, "c/d", BLOCK + 1), None);
        assert_eq!(
            hint.seek(&source, "e/f", BLOCK + crate::VERIFY_WINDOW + 1),
            lexical_prefix_upper("e/")
        );
    }

    #[test]
    fn a_populated_directory_delays_but_does_not_disable_sparse_seeks() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        std::fs::create_dir(tmp.path().join("busy")).unwrap();
        std::fs::write(tmp.path().join("busy/file"), b"present").unwrap();
        std::fs::create_dir(tmp.path().join("empty")).unwrap();

        let mut hint = DirectoryHint::default();
        let mut seek = |path, visited| hint.seek(&source, path, visited);
        assert_eq!(seek("busy/file", BLOCK), None);
        // An early listing would immediately skip the empty directory.
        assert_eq!(seek("empty/first", 2 * BLOCK), None);
        assert_eq!(seek("empty/middle", BLOCK + crate::VERIFY_WINDOW), None);
        assert_eq!(
            seek("empty/last", 2 * BLOCK + crate::VERIFY_WINDOW),
            lexical_prefix_upper("empty/")
        );
    }
}
