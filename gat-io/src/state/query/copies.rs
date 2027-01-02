//! Candidate discovery on a pinned desired generation. SQLite indexes a
//! short prefix, checks the entire digest and yields rows in path order.
//! The selection and the caller's ownership policy still decide eligibility.

use super::{
    DESIRED_PATHS_FROM, DESIRED_RANGE, DesiredQuery, DesiredWalk, ExcludedRanges, LexicalRange,
    descendant_range,
};
use crate::state::{
    Result, StateStore, decode_path, decode_path_ref, materialized::prior_identity, text_column,
};
use crate::worktree::FileIdentity;
use gat_core::lexical_path::{GatPath, GatPathRef};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use std::cell::OnceCell;

// A clean generation needs only the primary-key seek. For a dirty one
// also check whether another destination could require a replacement.
// CASE keeps the reverse seek out of the clean and known-replacement paths.
const PREFERRED: &str = "SELECT path, desired_oid, materialized_oid, materialized_proof,
    CASE WHEN ?3 AND (materialized_oid IS NULL OR materialized_oid = ?1)
         THEN NOT EXISTS (
             SELECT 1 FROM state WHERE substr(desired_oid,1,6) = substr(?1,1,6)
             AND path <> ?2 AND desired_oid = ?1
         ) ELSE 0 END
    FROM state WHERE path = ?2 AND desired_oid = ?1";

pub(crate) struct PreferredCopy {
    pub prior: Option<FileIdentity>,
    /// This path is the only destination and has no older checkout.
    pub standalone: bool,
}

const CANDIDATES: &str = "SELECT path, desired_oid, materialized_oid, materialized_proof
    FROM state WHERE substr(desired_oid,1,6) = substr(?1,1,6)
    AND path >= ?2 AND path <> ?3 AND desired_oid = ?1
    AND (?4 = 0 OR dirty = 1) ORDER BY path";

pub(crate) struct CopyQuery<'a> {
    store: &'a StateStore,
    selection: &'a Selection,
    ranges: Vec<LexicalRange>,
    unique: OnceCell<bool>,
    dirty_only: bool,
}

impl<'a> CopyQuery<'a> {
    pub(crate) fn new(store: &'a StateStore, selection: &'a Selection) -> Self {
        Self {
            store,
            selection,
            unique: OnceCell::new(),
            dirty_only: false,
            ranges: ExcludedRanges::new(selection)
                .included(DesiredQuery::for_selection(selection).span.into_ranges()),
        }
    }

    /// Match the trusted checkout cursor before decoding any stat proofs.
    #[must_use]
    pub(crate) const fn dirty_only(mut self, enabled: bool) -> Self {
        self.dirty_only = enabled;
        self
    }

    pub(crate) fn has_dirty(&self) -> Result<bool> {
        self.store.has_dirty()
    }

    fn range_from(&self, lower: &str) -> Option<&LexicalRange> {
        let start = self
            .ranges
            .partition_point(|range| range.upper.as_deref().is_some_and(|end| end <= lower));
        self.ranges.get(start)
    }

    /// Prove absence over the whole selected generation with a handful
    /// of path-only seeks. A missing ancestor can cover millions of paths.
    /// An inconclusive probe must leave ordinary discovery available.
    pub(crate) fn all_absent(
        &self,
        mut absent: impl FnMut(&GatPath) -> Option<DesiredWalk>,
    ) -> Result<bool> {
        const SEEK_LIMIT: usize = 32;
        let mut stmt = self.store.conn.prepare_cached(DESIRED_PATHS_FROM)?;
        let mut lower = String::new();
        for _ in 0..SEEK_LIMIT {
            let Some(range) = self.range_from(&lower) else {
                return Ok(true);
            };
            let mut rows = stmt.query([lower.as_str().max(&range.lower)])?;
            let Some(row) = rows.next()? else {
                return Ok(true);
            };
            let name = text_column(row, 0)?;
            if range.upper.as_deref().is_some_and(|end| name >= end) {
                name.clone_into(&mut lower);
                continue;
            }
            if self.selection.matches_str(name) {
                let path = decode_path(name.to_owned(), "worktree copy")?;
                let Some(step) = absent(&path) else {
                    return Ok(false);
                };
                if let Some(parent) = step.skipped_ancestor(path.as_borrowed()) {
                    lower = descendant_range(parent.as_str()).1;
                    continue;
                }
            }
            name.clone_into(&mut lower);
            lower.push('\0');
        }
        Ok(false)
    }

    /// A short, occupied subtree can still have no usable copies. If all
    /// identities are unique, a verified representative is the only file
    /// worth probing for its object. Retain the answer for this generation,
    /// never the filesystem observations.
    pub(crate) fn proves_unique_oids(&self) -> bool {
        *self
            .unique
            .get_or_init(|| self.unique_in_span().unwrap_or(false))
    }

    fn unique_in_span(&self) -> Result<bool> {
        const MAX_ROWS: usize = 1024;
        let (Some(first), Some(last)) = (self.ranges.first(), self.ranges.last()) else {
            return Ok(true);
        };
        // The extra row distinguishes a complete span from a truncated
        // one. Unselected rows in gaps can only force the indexed search.
        let (unbounded, bounded) = DESIRED_RANGE;
        let rows = if last.upper.is_some() {
            bounded
        } else {
            unbounded
        };
        let sql = format!(
            "SELECT count(*) <= {MAX_ROWS} AND count(*) = count(DISTINCT desired_oid)
             FROM ({rows} LIMIT {MAX_ROWS} + 1)"
        );
        let bounds = std::iter::once(&first.lower).chain(&last.upper);
        Ok(self
            .store
            .conn
            .prepare(&sql)?
            .query_row(rusqlite::params_from_iter(bounds), |row| row.get(0))?)
    }

    /// Match the preferred path within the selection. The replacement
    /// check covers the whole generation, including unselected copies.
    pub(crate) fn preferred(
        &self,
        oid: Oid,
        path: &GatPath,
        check_replacements: bool,
    ) -> Result<Option<PreferredCopy>> {
        if !self.selection.matches(path) {
            return Ok(None);
        }
        let mut stmt = self.store.conn.prepare_cached(PREFERRED)?;
        let mut rows = stmt.query((oid.as_bytes(), path.as_str(), check_replacements))?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(PreferredCopy {
            prior: prior_identity(row, path)?,
            standalone: row.get(4)?,
        }))
    }

    /// Stop stepping the statement as soon as the caller fills a page.
    /// Applying a SQL LIMIT before filtering would lose eligible copies.
    pub(crate) fn visit(
        &self,
        oid: Oid,
        preferred: Option<&GatPath>,
        after: Option<&GatPath>,
        mut visit: impl FnMut(GatPath, Option<FileIdentity>) -> bool,
    ) -> Result<()> {
        self.visit_rows(oid, preferred, after, |name, row| {
            let path = decode_path(name.to_owned(), "worktree copy")?;
            let prior = prior_identity(row, &path)?;
            Ok(visit(path, prior))
        })
    }

    fn visit_rows(
        &self,
        oid: Oid,
        preferred: Option<&GatPath>,
        after: Option<&GatPath>,
        mut visit: impl FnMut(&str, &rusqlite::Row<'_>) -> Result<bool>,
    ) -> Result<()> {
        let resume = after.map_or_else(String::new, |path| format!("{path}\0"));
        let Some(mut range) = self.range_from(&resume) else {
            return Ok(());
        };
        let mut lower = resume.as_str().max(&range.lower);
        let mut stmt = self.store.conn.prepare_cached(CANDIDATES)?;
        loop {
            let mut rows = stmt.query((
                oid.as_bytes(),
                lower,
                preferred.map_or("", GatPath::as_str),
                self.dirty_only,
            ))?;
            loop {
                let Some(row) = rows.next()? else {
                    return Ok(());
                };
                let name = text_column(row, 0)?;
                if let Some(end) = &range.upper
                    && name >= end.as_str()
                {
                    // This is the next copy of this OID. Keep the current
                    // row if it belongs to a later range. Only a gap needs
                    // another seek.
                    let Some(next) = self.range_from(name) else {
                        return Ok(());
                    };
                    range = next;
                    if name < range.lower.as_str() {
                        lower = &range.lower;
                        break;
                    }
                }
                #[cfg(any(test, feature = "test-support"))]
                crate::state::test_support::record_candidate_row_visited();
                if self.selection.matches_str(name) && !visit(name, row)? {
                    return Ok(());
                }
            }
        }
    }
}

/// Earlier paths in a single ordered walk of the current selection.
/// The filter only rules out lookups. A hit always requires a full OID
/// match and a selected, strictly earlier path in the pinned generation.
pub struct EarlierCopies<'a> {
    query: CopyQuery<'a>,
    recorded: crate::oid_filter::OidFilter<{ 4 * 1024 * 1024 }>,
}

impl<'a> EarlierCopies<'a> {
    #[must_use]
    pub fn new(store: &'a StateStore, selection: &'a Selection) -> Self {
        Self {
            query: CopyQuery::new(store, selection),
            recorded: Default::default(),
        }
    }

    /// Record an object whose earlier destinations may require an index lookup.
    pub fn remember(&mut self, oid: &Oid) {
        self.recorded.insert(oid);
    }

    /// Once the current selection has finished, a historical request
    /// can match any selected path, even one after its historical name.
    pub fn contains(&self, oid: Oid) -> Result<bool> {
        if !self.recorded.may_contain(&oid) {
            return Ok(false);
        }
        let mut found = false;
        self.query.visit_rows(oid, None, None, |_, _| {
            found = true;
            Ok(false)
        })?;
        Ok(found)
    }

    /// The caller applies any additional eligibility and routing policy.
    /// No materialization data is decoded for a transfer selection.
    pub fn visit(
        &self,
        oid: Oid,
        before: GatPathRef<'_>,
        mut visit: impl FnMut(GatPathRef<'_>) -> bool,
    ) -> Result<()> {
        if !self.recorded.may_contain(&oid) {
            return Ok(());
        }
        self.query.visit_rows(oid, None, None, |name, _| {
            if name >= before.as_str() {
                return Ok(false);
            }
            Ok(visit(decode_path_ref(name, "selected copy")?))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lock::Entry;

    #[test]
    fn uniqueness_requires_a_complete_bounded_span_and_compares_full_oids() {
        use gat_core::lexical_path::GatSubpath;

        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let mut entries: Vec<_> = (0_u32..1025)
            .map(|n| {
                let mut bytes = [0; 32];
                bytes[28..].copy_from_slice(&n.to_be_bytes());
                Entry {
                    path: GatPath::parse_canonical(&format!("data/{n:04}")).unwrap(),
                    oid: Oid::from_bytes(bytes),
                }
            })
            .collect();
        let levels = crate::lock::LockShardLevels::FLAT;
        let mut extra = entries.pop().unwrap();
        extra.path = GatPath::parse_canonical("other").unwrap();
        let data = Selection::from_scope_patterns(
            GatSubpath::Path(GatPath::parse_canonical("data").unwrap()),
            Vec::new(),
            Vec::new(),
        );
        store.upsert_desired_for_test(&entries, levels).unwrap();
        store
            .upsert_desired_for_test(std::slice::from_ref(&extra), levels)
            .unwrap();
        assert!(CopyQuery::new(&store, &data).proves_unique_oids());
        assert!(!CopyQuery::new(&store, &Selection::root()).proves_unique_oids());

        extra.oid = entries[0].oid;
        store
            .upsert_desired_for_test(std::slice::from_ref(&extra), levels)
            .unwrap();
        assert!(CopyQuery::new(&store, &data).proves_unique_oids());
        extra.path = entries.last().unwrap().path.clone();
        store.upsert_desired_for_test(&[extra], levels).unwrap();
        assert!(!CopyQuery::new(&store, &data).proves_unique_oids());
    }

    #[test]
    fn an_inconclusive_probe_does_not_walk_the_selection_or_rule_out_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let entries: Vec<_> = (0..256)
            .map(|n| Entry {
                path: GatPath::parse_canonical(&format!("file-{n:03}")).unwrap(),
                oid: Oid::from_bytes([7; 32]),
            })
            .collect();
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let selection = Selection::root();
        let query = CopyQuery::new(&store, &selection);
        let mut probes = 0;
        let empty = query
            .all_absent(|_| {
                probes += 1;
                Some(DesiredWalk::Next)
            })
            .unwrap();
        assert!(!empty);
        assert!(probes > 0 && probes < entries.len());
        assert!(!query.all_absent(|_| None).unwrap());
    }

    #[test]
    fn the_index_seeks_by_prefix_and_resumes_by_path_without_sorting() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let store = StateStore::open(&repo).unwrap();
        for sql in [CANDIDATES, PREFERRED] {
            let mut explain = store
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let count = explain.parameter_count();
            let params: &[&dyn rusqlite::ToSql] = &[&[0u8; 32], &"", &"", &true];
            let plan = explain
                .query_map(&params[..count], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("\n");
            assert!(
                plan.contains("SEARCH state USING INDEX state_by_oid_prefix"),
                "{plan}"
            );
            assert!(!plan.contains("TEMP B-TREE"), "{plan}");
        }
    }

    #[test]
    fn a_prefix_collision_and_a_retired_row_are_not_alternates() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let mut bytes = [7; 32];
        let target = Oid::from_bytes(bytes);
        bytes[6] = 8;
        let collision = Oid::from_bytes(bytes);
        let path = |name| GatPath::parse_canonical(name).unwrap();
        let update = |store: &mut StateStore, oid| {
            store
                .upsert_desired_for_test(
                    &[
                        Entry {
                            path: path("a"),
                            oid: target,
                        },
                        Entry {
                            path: path("b"),
                            oid,
                        },
                    ],
                    crate::lock::LockShardLevels::FLAT,
                )
                .unwrap();
        };
        update(&mut store, collision);
        store
            .conn
            .execute(
                "INSERT INTO state(path, stored_oid) VALUES ('old',?1)",
                [target.as_bytes()],
            )
            .unwrap();
        let selection = Selection::root();
        for (oid, expected) in [(collision, false), (target, true), (collision, false)] {
            update(&mut store, oid);
            let query = CopyQuery::new(&store, &selection);
            let first = path("a");
            let copy = query.preferred(target, &first, true).unwrap().unwrap();
            assert_eq!(copy.standalone, !expected);
            let unchecked = query.preferred(target, &first, false).unwrap().unwrap();
            assert!(!unchecked.standalone);
            let mut copies = Vec::new();
            query
                .visit(target, Some(&first), None, |name, _| {
                    copies.push(name);
                    true
                })
                .unwrap();
            assert_eq!(
                copies,
                if expected {
                    vec![path("b")]
                } else {
                    Vec::new()
                }
            );
        }
    }

    #[test]
    fn previous_copies_skip_excluded_subtrees_and_never_trust_filter_hits() {
        use gat_core::globs::GatGlobPattern;
        use gat_core::lexical_path::GatSubpath;

        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes([7; 32]);
        // Identical prefix and filter positions, distinct full identity.
        let mut bytes = *oid.as_bytes();
        bytes[31] ^= 1;
        let other = Oid::from_bytes(bytes);
        let path = |name| GatPath::parse_canonical(name).unwrap();
        let mut entries = (0..256)
            .map(|n| Entry {
                path: GatPath::parse_canonical(&format!("skip/{n:03}")).unwrap(),
                oid,
            })
            .collect::<Vec<_>>();
        entries.extend([
            Entry {
                path: path("skip0"),
                oid,
            },
            Entry {
                path: path("y"),
                oid: other,
            },
            Entry {
                path: path("z"),
                oid,
            },
        ]);
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let selection = Selection::from_scope_patterns(
            GatSubpath::Root,
            Vec::new(),
            vec![GatGlobPattern::parse("skip/**").unwrap()],
        );
        let mut earlier = EarlierCopies::new(&store, &selection);
        earlier.remember(&oid);
        assert!(earlier.recorded.may_contain(&other));
        let before = crate::state::test_support::snapshot().candidate_rows;
        let mut found = Vec::new();
        for id in [oid, other] {
            earlier
                .visit(
                    id,
                    path(if id == oid { "z" } else { "y" }).as_borrowed(),
                    |name| {
                        found.push(name.to_owned());
                        true
                    },
                )
                .unwrap();
        }
        assert_eq!(found, [path("skip0")]);
        assert!(crate::state::test_support::snapshot().candidate_rows - before <= 3);
    }

    #[test]
    fn copy_lookups_seek_to_the_scope_before_paging_or_checking_globs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes([7; 32]);
        let path = |name| GatPath::parse_canonical(name).unwrap();
        std::fs::create_dir(tmp.path().join("m")).unwrap();
        let entries = ["a", "m.bin", "m.aux", "m/a", "m/b", "m/z", "m0", "z"].map(|name| Entry {
            path: path(name),
            oid,
        });
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let selection = |name| {
            Selection::from_scope_patterns(
                gat_core::lexical_path::GatSubpath::Path(path(name)),
                Vec::new(),
                Vec::new(),
            )
        };
        for (scope, after, expected) in [
            ("m.bin", None, vec![path("m.bin")]),
            ("m", None, vec![path("m/a"), path("m/b"), path("m/z")]),
            ("m", Some(path("m/b")), vec![path("m/z")]),
            ("m.bin", Some(path("m.bin")), Vec::new()),
        ] {
            let before = crate::state::test_support::snapshot().candidate_rows;
            let mut paths = Vec::new();
            CopyQuery::new(&store, &selection(scope))
                .visit(oid, None, after.as_ref(), |p, _| {
                    paths.push(p);
                    true
                })
                .unwrap();
            assert_eq!(paths, expected);
            assert_eq!(
                crate::state::test_support::snapshot().candidate_rows - before,
                paths.len()
            );
        }

        let selection = Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Path(path("m")),
            vec![gat_core::globs::GatGlobPattern::parse("[ab]").unwrap()],
            vec![gat_core::globs::GatGlobPattern::parse("a").unwrap()],
        );
        let mut paths = Vec::new();
        CopyQuery::new(&store, &selection)
            .visit(oid, None, None, |name, _| {
                paths.push(name);
                true
            })
            .unwrap();
        assert_eq!(paths, [path("m/b")]);
    }

    #[test]
    fn distant_copies_skip_empty_include_ranges_in_one_seek() {
        use gat_core::globs::GatGlobPattern;
        use gat_core::lexical_path::GatSubpath;

        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes([7; 32]);
        let copies = ["dir/002", "dir/128", "dir/255"].map(|name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid,
        });
        store
            .upsert_desired_for_test(&copies, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let selection = Selection::from_scope_patterns(
            GatSubpath::Root,
            (0..256)
                .map(|n| GatGlobPattern::parse(&format!("dir/{n:03}")).unwrap())
                .collect(),
            Vec::new(),
        );
        let mut found = Vec::new();
        CopyQuery::new(&store, &selection)
            .visit(oid, None, None, |path, _| {
                found.push(path);
                true
            })
            .unwrap();
        assert_eq!(found, copies.map(|entry| entry.path));
        let stmt = store.conn.prepare_cached(CANDIDATES).unwrap();
        assert_eq!(stmt.get_status(rusqlite::StatementStatus::Run), 1);
    }

    #[test]
    fn copy_lookups_seek_across_includes_and_resume_in_path_order() {
        use gat_core::globs::GatGlobPattern;
        use gat_core::lexical_path::GatSubpath;

        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes([7; 32]);
        let path = |name| GatPath::parse_canonical(name).unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        let entries: Vec<_> = (0..256)
            .map(|i| Entry {
                path: GatPath::parse_canonical(&format!("dir/{i:03}")).unwrap(),
                oid,
            })
            .collect();
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        for (scope, includes, expected) in [
            (GatSubpath::Root, vec!["dir/145"], vec![145]),
            (GatSubpath::Root, vec!["dir/25*"], (250..256).collect()),
            (
                GatSubpath::Path(path("dir")),
                vec!["250", "001", "24*", "242"],
                vec![1, 240, 241, 242, 243, 244, 245, 246, 247, 248, 249, 250],
            ),
            (
                GatSubpath::Root,
                vec!["dir/000", "dir/254", "dir/255"],
                vec![0, 254, 255],
            ),
        ] {
            let selection = Selection::from_scope_patterns(
                scope,
                includes
                    .into_iter()
                    .map(|pattern| GatGlobPattern::parse(pattern).unwrap())
                    .collect(),
                Vec::new(),
            );
            let query = CopyQuery::new(&store, &selection);
            let before = crate::state::test_support::snapshot().candidate_rows;
            let mut found = Vec::new();
            loop {
                let mut next = None;
                query
                    .visit(oid, None, found.last(), |path, _| {
                        next = Some(path);
                        false
                    })
                    .unwrap();
                let Some(next) = next else { break };
                found.push(next);
                assert!(found.len() <= expected.len());
            }
            assert_eq!(
                found,
                expected
                    .iter()
                    .map(|&i: &usize| entries[i].path.clone())
                    .collect::<Vec<_>>()
            );
            let visited = crate::state::test_support::snapshot().candidate_rows - before;
            // All pages reuse the same restricted scan. No row in the
            // gaps between the includes should enter the lookup.
            assert_eq!(visited, expected.len());
        }
    }
}
