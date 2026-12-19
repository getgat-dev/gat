//! Candidate discovery on a pinned desired generation. SQLite indexes a
//! short prefix, checks the entire digest and yields rows in path order.
//! The selection and the caller's ownership policy still decide eligibility.

use super::{DesiredQuery, LexicalRange};
use crate::state::{Result, StateStore, decode_path, materialized::prior_identity, text_column};
use crate::worktree::FileIdentity;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_core::selection::Selection;

const FIRST: &str = "SELECT path, desired_oid, materialized_oid, materialized_proof
    FROM state WHERE path = ?2 AND desired_oid = ?1";

const ALTERNATE: &str = "SELECT 1 FROM state WHERE substr(desired_oid,1,6) = substr(?1,1,6)
    AND path <> ?2 AND desired_oid = ?1 LIMIT 1";

const CANDIDATES: &str = "SELECT path, desired_oid, materialized_oid, materialized_proof
    FROM state WHERE substr(desired_oid,1,6) = substr(?1,1,6)
    AND path >= ?2 AND path <> ?3 AND desired_oid = ?1 ORDER BY path";

pub(crate) struct CopyQuery<'a> {
    store: &'a StateStore,
    selection: &'a Selection,
    ranges: Vec<LexicalRange>,
}

impl<'a> CopyQuery<'a> {
    pub(crate) fn new(store: &'a StateStore, selection: &'a Selection) -> Self {
        Self {
            store,
            selection,
            ranges: DesiredQuery::for_selection(selection).span.into_ranges(),
        }
    }

    pub(crate) fn has_dirty(&self) -> Result<bool> {
        self.store.has_dirty()
    }

    pub(crate) fn direct(
        &self,
        oid: Oid,
        path: GatPath,
    ) -> Result<Option<(GatPath, Option<FileIdentity>)>> {
        if !self.selection.matches(&path) {
            return Ok(None);
        }
        let mut stmt = self.store.conn.prepare_cached(FIRST)?;
        let mut rows = stmt.query((oid.as_bytes(), path.as_str()))?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let prior = prior_identity(row, &path)?;
        Ok(Some((path, prior)))
    }

    /// Check the entire generation, including destinations outside the selection.
    pub(crate) fn has_alternate(&self, oid: Oid, path: &GatPath) -> Result<bool> {
        Ok(self
            .store
            .conn
            .prepare_cached(ALTERNATE)?
            .exists((oid.as_bytes(), path.as_str()))?)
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
        let mut stmt = self.store.conn.prepare_cached(CANDIDATES)?;
        let resume = after.map(|path| format!("{path}\0"));
        let mut lower = resume.as_deref().unwrap_or_default();
        let mut ranges = self.ranges.as_slice();
        loop {
            let start = ranges
                .partition_point(|range| range.upper.as_deref().is_some_and(|end| end <= lower));
            ranges = &ranges[start..];
            let Some(range) = ranges.first() else {
                return Ok(());
            };
            let mut rows = stmt.query((
                oid.as_bytes(),
                lower.max(&range.lower),
                preferred.map_or("", GatPath::as_str),
            ))?;
            loop {
                let Some(row) = rows.next()? else {
                    return Ok(());
                };
                let name = text_column(row, 0)?;
                if let Some(end) = &range.upper
                    && name >= end.as_str()
                {
                    lower = end;
                    break;
                }
                #[cfg(any(test, feature = "test-support"))]
                super::test_support::record_candidate_row_visited();
                if self.selection.matches_str(name) {
                    let path = decode_path(name.to_owned(), "worktree copy")?;
                    let prior = prior_identity(row, &path)?;
                    if !visit(path, prior) {
                        return Ok(());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lock::Entry;

    #[test]
    fn the_index_seeks_by_prefix_and_resumes_by_path_without_sorting() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let store = StateStore::open(&repo).unwrap();
        for sql in [CANDIDATES, ALTERNATE] {
            let mut explain = store
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let count = explain.parameter_count();
            let params: &[&dyn rusqlite::ToSql] = &[&[0u8; 32], &"", &""];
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
                "INSERT INTO state(path, materialized_oid) VALUES ('old',?1)",
                [target.as_bytes()],
            )
            .unwrap();
        let selection = Selection::root();
        for (oid, expected) in [(collision, false), (target, true), (collision, false)] {
            update(&mut store, oid);
            let query = CopyQuery::new(&store, &selection);
            let (first, _) = query.direct(target, path("a")).unwrap().unwrap();
            assert_eq!(query.has_alternate(target, &first).unwrap(), expected);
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
            let before = crate::state::test_support::snapshot().3;
            let mut paths = Vec::new();
            CopyQuery::new(&store, &selection(scope))
                .visit(oid, None, after.as_ref(), |p, _| {
                    paths.push(p);
                    true
                })
                .unwrap();
            assert_eq!(paths, expected);
            assert_eq!(
                crate::state::test_support::snapshot().3 - before,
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
            let before = crate::state::test_support::snapshot().3;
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
            let visited = crate::state::test_support::snapshot().3 - before;
            // All pages reuse the same restricted scan. No row in the
            // gaps between the includes should enter the lookup.
            assert_eq!(visited, expected.len());
        }
    }
}
