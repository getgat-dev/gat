//! Recover from the selected generation without a persistent reverse index.
//! A lookup records short digest prefixes and block numbers. Searches for a
//! second copy can omit known singletons before reading their names.
//! Exact identities and proofs are retrieved in bounded primary-key ranges.

use super::RecoveryBlock;
use crate::state::duplicates::{DuplicateSummary, Repeats};
use crate::state::{
    Result, StateResultExt, StateStore, decode_path, materialized::prior_identity, text_column,
};
use crate::worktree::{FileIdentity, WorktreeSource};
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use std::cell::OnceCell;

const CANDIDATES: &str = "SELECT path, desired_oid, materialized_oid, materialized_proof
    FROM state WHERE path >= ?1 AND path < ?2
    AND desired_oid = ?3 AND path <> ?4 ORDER BY path";

/// Short digest prefixes identify small ranges that may contain another
/// selected working copy. A match always needs the full desired digest
/// from the pinned ledger and the working file's actual bytes.
#[derive(Debug, Default)]
pub struct RecoveryHints {
    last: Option<RecoveryBlock>,
    keys: Vec<(u32, u32)>,
    bounds: Vec<(String, String)>,
}

impl RecoveryHints {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The caller visits eligible working files in bytewise path order.
    pub fn record(&mut self, entry: &Entry, block: RecoveryBlock) {
        self.push(entry.path.as_str(), Self::prefix(&entry.oid), block);
    }

    const fn prefix(oid: &Oid) -> u32 {
        let &[a, b, c, d, ..] = oid.as_bytes();
        u32::from_ne_bytes([a, b, c, d])
    }

    fn push(&mut self, path: &str, prefix: u32, group: RecoveryBlock) {
        if self.last.replace(group) != Some(group) && self.bounds.len() < u32::MAX as usize {
            self.bounds
                .push((path.to_owned(), String::with_capacity(path.len() + 1)));
        }
        let block = self.bounds.len() - 1;
        path.clone_into(&mut self.bounds[block].1);
        let key = (prefix, u32::try_from(block).expect("bounded block number"));
        if self.keys.last() != Some(&key) {
            self.keys.push(key);
        }
    }

    fn finish(mut self) -> Self {
        // A trailing NUL makes the last path an exclusive upper bound,
        // like the selection intervals used for disjoint glob includes.
        for (_, last) in &mut self.bounds {
            last.push('\0');
        }
        self.keys.sort_unstable();
        self.keys.dedup();
        self
    }

    pub(crate) fn may_contain(&self, oid: &Oid) -> bool {
        self.keys
            .binary_search_by_key(&Self::prefix(oid), |&(key, _)| key)
            .is_ok()
    }

    fn load(
        store: &StateStore,
        selection: &Selection,
        source: &WorktreeSource,
        repeats: Option<&Repeats>,
    ) -> Result<Self> {
        let mut blocks = Self::default();
        store.walk_selection(selection, Some(source), |item| -> Result<()> {
            let Some(bytes) = item.row.get::<_, Option<[u8; 32]>>(1)? else {
                return Ok(());
            };
            let oid = Oid::from_bytes(bytes);
            if repeats.is_none_or(|filter| filter.may_contain(&oid)) {
                blocks.push(item.name()?, Self::prefix(&oid), item.block);
            }
            Ok(())
        })?;
        Ok(blocks.finish())
    }

    fn ranges<'a>(&'a self, oid: &Oid, after: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
        let prefix = Self::prefix(oid);
        let first = self
            .bounds
            .partition_point(|(_, last)| last.as_str() <= after);
        let start = self
            .keys
            .partition_point(|&(key, n)| key < prefix || (key == prefix && (n as usize) < first));
        self.keys[start..]
            .iter()
            .take_while(move |(key, _)| *key == prefix)
            .map(move |&(_, n)| {
                let (lo, hi) = &self.bounds[n as usize];
                (lo.as_str().max(after), hi.as_str())
            })
    }
}

pub(crate) struct CopyQuery<'a> {
    store: &'a StateStore,
    selection: &'a Selection,
    repeats: OnceCell<Option<Repeats>>,
    ranges: Option<CopyRanges>,
}

/// A lookup built for additional copies omits singletons. Only a
/// successful direct lookup can establish that the first copy was tried.
struct CopyRanges {
    hints: RecoveryHints,
    alternates_only: bool,
}

impl<'a> CopyQuery<'a> {
    pub(crate) const fn new(store: &'a StateStore, selection: &'a Selection) -> Self {
        Self {
            store,
            selection,
            repeats: OnceCell::new(),
            ranges: None,
        }
    }

    pub(crate) fn restrict(&mut self, hints: RecoveryHints) {
        self.ranges = Some(CopyRanges {
            hints: hints.finish(),
            alternates_only: false,
        });
    }

    pub(crate) fn has_dirty(&self) -> Result<bool> {
        self.store.has_dirty()
    }

    pub(crate) fn may_contain(&self, oid: &Oid) -> bool {
        self.ranges
            .as_ref()
            .is_none_or(|ranges| ranges.alternates_only || ranges.hints.may_contain(oid))
    }

    fn repeats(&self) -> Option<&Repeats> {
        self.repeats
            .get_or_init(|| DuplicateSummary::load(self.store))
            .as_ref()
    }

    /// Only a confirmed direct lookup accounts for the first occurrence.
    pub(crate) fn is_singleton(&self, oid: &Oid) -> bool {
        self.repeats()
            .is_some_and(|filter| !filter.may_contain(oid))
    }

    pub(crate) fn direct(
        &self,
        oid: Oid,
        path: GatPath,
    ) -> Result<Option<(GatPath, Option<FileIdentity>)>> {
        if !self.selection.matches(&path) {
            return Ok(None);
        }
        let mut stmt = self.store.conn.prepare_cached(
            "SELECT path, desired_oid, materialized_oid, materialized_proof
             FROM state WHERE path = ?1 AND desired_oid = ?2",
        )?;
        let mut rows = stmt.query((path.as_str(), oid.as_bytes()))?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let prior = prior_identity(row, &path)?;
        Ok(Some((path, prior)))
    }

    pub(crate) fn visit(
        &mut self,
        source: &WorktreeSource,
        oid: Oid,
        preferred: Option<&GatPath>,
        after: Option<&GatPath>,
        mut visit: impl FnMut(GatPath, Option<FileIdentity>) -> bool,
    ) -> Result<()> {
        let ranges = match &self.ranges {
            Some(ranges) if preferred.is_some() || !ranges.alternates_only => ranges,
            _ => {
                if preferred.is_some() && self.is_singleton(&oid) {
                    return Ok(());
                }
                let repeats = preferred.and_then(|_| self.repeats());
                self.ranges.insert(CopyRanges {
                    hints: RecoveryHints::load(self.store, self.selection, source, repeats)?,
                    alternates_only: repeats.is_some(),
                })
            }
        };
        let after = after.map_or("", GatPath::as_str);
        let mut stmt = self
            .store
            .conn
            .prepare_cached(CANDIDATES)
            .state_context("preparing worktree copy lookup")?;
        for (lower, upper) in ranges.hints.ranges(&oid, after) {
            let mut rows = stmt.query((lower, upper, oid.as_bytes(), after))?;
            while let Some(row) = rows.next()? {
                let name = text_column(row, 0)?;
                if preferred.is_none_or(|path| path.as_str() != name)
                    && self.selection.matches_str(name)
                {
                    let path = decode_path(name.to_owned(), "worktree copy")?;
                    let prior = prior_identity(row, &path)?;
                    if !visit(path, prior) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{CheckoutRow, checkout::BLOCK};
    use super::*;

    fn validation_hints(store: &StateStore, selection: &Selection) -> RecoveryHints {
        let mut hints = RecoveryHints::default();
        store
            .visit_checkout(selection, |row| -> Result<()> {
                if let CheckoutRow::Desired { entry, block, .. } = row {
                    hints.record(&entry, block);
                }
                Ok(())
            })
            .unwrap();
        hints
    }

    #[test]
    fn a_single_miss_needs_no_block_map_and_only_repeats_need_a_search() {
        use crate::state::{ChangedShard, ShardIdentity};
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let source = repo.worktree_client().source();
        let mut entries: Vec<_> = (0..4096_u32)
            .map(|i| Entry {
                path: GatPath::parse_canonical(&format!("f{i:04}")).unwrap(),
                oid: Oid::from_bytes(*blake3::hash(&i.to_le_bytes()).as_bytes()),
            })
            .collect();
        entries[4095].oid = entries[0].oid;
        entries[4094].oid = entries[1].oid;
        entries[2048].oid = entries[0].oid;
        for index in [0, 3, 2048, 4094, 4095] {
            std::fs::write(tmp.path().join(entries[index].path.as_str()), []).unwrap();
        }
        store.upsert_many(&entries).unwrap();
        store
            .apply_shard_refresh(
                &[ChangedShard {
                    shard_id: crate::lock::LockShardId::flat(),
                    prior_identity: None,
                    identity: ShardIdentity::from_bytes([1; 32]),
                    proof: None,
                    entries: entries.clone(),
                }],
                &[],
                &[],
            )
            .unwrap();
        let selection = Selection::root();
        let mut query = CopyQuery::new(&store, &selection);
        let alternatives = |query: &mut CopyQuery<'_>, entry: &Entry| {
            let mut found = Vec::new();
            query
                .visit(&source, entry.oid, Some(&entry.path), None, |path, _| {
                    found.push(path);
                    true
                })
                .unwrap();
            found
        };
        let visited = || crate::state::test_support::snapshot().3;
        let before = visited();
        assert!(alternatives(&mut query, &entries[2]).is_empty());
        assert_eq!(visited(), before);
        assert!(query.ranges.is_none());
        // All pages and later misses share one set of possible repeats.
        let target = &entries[4095];
        let mut found = Vec::new();
        for expected in [0, 2048] {
            let after = found.last().cloned();
            query
                .visit(
                    &source,
                    target.oid,
                    Some(&target.path),
                    after.as_ref(),
                    |path, _| {
                        found.push(path);
                        false
                    },
                )
                .unwrap();
            assert_eq!(found.last(), Some(&entries[expected].path));
        }
        let ranges = query.ranges.as_ref().unwrap();
        assert!(ranges.alternates_only);
        assert!(ranges.hints.keys.len() <= 5);
        let pruned = visited();
        assert!(pruned - before < entries.len() / 2);
        assert!(query.may_contain(&entries[3].oid));
        assert_eq!(
            alternatives(&mut query, &entries[1]),
            [entries[4094].path.clone()]
        );
        assert_eq!(visited(), pruned);
        // A request without a preferred path still needs its first copy.
        let mut found = Vec::new();
        query
            .visit(&source, entries[3].oid, None, None, |path, _| {
                found.push(path);
                true
            })
            .unwrap();
        assert_eq!(found, [entries[3].path.clone()]);
        assert!(!query.ranges.as_ref().unwrap().alternates_only);
    }

    #[test]
    fn copy_lookups_seek_to_the_scope_before_paging_or_checking_globs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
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
                .visit(&source, oid, None, after.as_ref(), |p, _| {
                    paths.push(p);
                    true
                })
                .unwrap();
            assert_eq!(paths, expected);
            assert_eq!(
                crate::state::test_support::snapshot().3 - before,
                if scope == "m" { 3 } else { 1 }
            );
        }

        let selection = Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Path(path("m")),
            vec![gat_core::globs::GatGlobPattern::parse("[ab]").unwrap()],
            vec![gat_core::globs::GatGlobPattern::parse("a").unwrap()],
        );
        let mut paths = Vec::new();
        CopyQuery::new(&store, &selection)
            .visit(&source, oid, None, None, |name, _| {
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
        let source = repo.worktree_client().source();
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
            let mut query = CopyQuery::new(&store, &selection);
            let before = crate::state::test_support::snapshot().3;
            let mut found = Vec::new();
            loop {
                let mut next = None;
                query
                    .visit(&source, oid, None, found.last(), |path, _| {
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

            // The same names can arrive adjacent in the warm validation
            // stream even if they are thousands of ledger rows apart.
            let mut warm = CopyQuery::new(&store, &selection);
            warm.restrict(validation_hints(&store, &selection));
            let ranges = warm.ranges.as_ref().unwrap().hints.ranges(&oid, "");
            let covered: Vec<_> = ranges
                .flat_map(|(lo, hi)| {
                    entries
                        .iter()
                        .filter(move |entry| (lo..hi).contains(&entry.path.as_str()))
                })
                .map(|entry| entry.path.clone())
                .collect();
            assert_eq!(covered, found);
            let mut copies = Vec::new();
            warm.visit(&source, oid, None, None, |name, _| {
                copies.push(name);
                true
            })
            .unwrap();
            assert_eq!(copies, found);
        }
    }

    #[test]
    fn recovery_ranges_count_excluded_and_materialized_only_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes([7; 32]);
        let entry = |name: &str| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid,
        };
        let entries = (0..4096)
            .map(|i| entry(&format!("excluded/{i:04}")))
            .chain(["anchor", "middle", "source"].map(entry))
            .collect::<Vec<_>>();
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let old = (0..4096)
            .map(|i| crate::MaterializedRow::from_entry(entry(&format!("old/{i:04}")), None))
            .collect::<Vec<_>>();
        store.upsert_rows(&old).unwrap();
        let selection = Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Root,
            vec![],
            ["e*/*", "o*/*"]
                .map(|s| gat_core::globs::GatGlobPattern::parse(s).unwrap())
                .into(),
        );
        for name in ["anchor", "middle", "source"] {
            std::fs::write(tmp.path().join(name), []).unwrap();
        }
        for from_validation in [true, false] {
            let mut query = CopyQuery::new(&store, &selection);
            if from_validation {
                query.restrict(validation_hints(&store, &selection));
            }
            let mut found = Vec::new();
            query
                .visit(&source, oid, None, None, |path, _| {
                    found.push(path);
                    true
                })
                .unwrap();
            assert_eq!(found, ["anchor", "middle", "source"].map(|s| entry(s).path));
            for (lo, hi) in query.ranges.as_ref().unwrap().hints.ranges(&oid, "") {
                let rows: i64 = store
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM state WHERE path >= ?1 AND path < ?2",
                        [lo, hi],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert!(
                    usize::try_from(rows).unwrap() <= BLOCK,
                    "{lo}..{hi} spans {rows} rows"
                );
            }
        }
    }

    #[test]
    fn hints_always_recheck_the_full_digest_and_resume_at_block_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes([7; 32]);
        let mut other = *oid.as_bytes();
        other[31] ^= 1;
        let other = Oid::from_bytes(other);
        let matches = [0, BLOCK - 1, BLOCK, BLOCK + 1, 3 * BLOCK - 1];
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        for i in matches {
            std::fs::write(tmp.path().join(format!("data/{i:03}")), []).unwrap();
        }
        let entries: Vec<_> = (0..3 * BLOCK)
            .map(|i| Entry {
                path: GatPath::parse_canonical(&format!("data/{i:03}")).unwrap(),
                oid: if matches.contains(&i) { oid } else { other },
            })
            .collect();
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        let selection = Selection::root();
        for from_validation in [false, true] {
            let mut query = CopyQuery::new(&store, &selection);
            if from_validation {
                query.restrict(validation_hints(&store, &selection));
            }
            assert!(
                query
                    .direct(oid, entries[1].path.clone())
                    .unwrap()
                    .is_none()
            );
            let mut paths = Vec::new();
            for i in matches {
                let mut next = None;
                query
                    .visit(&source, oid, None, paths.last(), |path, _| {
                        next = Some(path);
                        false
                    })
                    .unwrap();
                assert_eq!(next.as_ref(), Some(&entries[i].path));
                paths.push(next.unwrap());
            }
            query
                .visit(&source, oid, None, paths.last(), |_, _| {
                    panic!("duplicate path")
                })
                .unwrap();
            assert_eq!(query.ranges.as_ref().unwrap().hints.keys.len(), 3);
        }
    }

    #[test]
    fn recovery_skips_empty_ranges_but_keeps_late_candidates_in_sparse_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes([3; 32]);
        let entry = |name: &str| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid,
        };
        let mut desired: Vec<_> = (0..4096).map(|i| entry(&format!("data-{i:04}"))).collect();
        desired.extend((0..4096).map(|i| entry(&format!("models/{i:04}"))));
        let late = ["z-source", "z/last", "ä"].map(entry);
        desired.extend(late.clone());
        store
            .upsert_desired_for_test(&desired, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        std::fs::write(tmp.path().join("z-source"), []).unwrap();
        std::fs::create_dir(tmp.path().join("z")).unwrap();
        std::fs::write(tmp.path().join("z/last"), []).unwrap();
        std::fs::write(tmp.path().join("ä"), []).unwrap();
        let selection = Selection::root();
        let mut query = CopyQuery::new(&store, &selection);
        let before = crate::state::test_support::snapshot().3;
        let mut found = Vec::new();
        query
            .visit(&source, oid, None, None, |path, _| {
                found.push(path);
                true
            })
            .unwrap();
        let visited = crate::state::test_support::snapshot().3 - before;
        assert!(visited < 128, "{visited} rows visited");
        assert!(found.ends_with(&late.map(|entry| entry.path)));
    }

    #[test]
    fn recovery_seeks_past_missing_subtrees_in_occupied_checkouts() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let source = repo.worktree_client().source();
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes([9; 32]);
        let mut entries: Vec<_> = (0..4096)
            .map(|i| Entry {
                path: GatPath::parse_canonical(&format!("data/sets/{:03}/{i:04}", i / 64)).unwrap(),
                oid,
            })
            .collect();
        let last = entries.last().unwrap().path.clone();
        let other = GatPath::parse_canonical("z-copy").unwrap();
        entries.push(Entry {
            path: other.clone(),
            oid,
        });
        store
            .upsert_desired_for_test(&entries, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        for i in 0..96 {
            std::fs::write(tmp.path().join(format!("note-{i}")), []).unwrap();
        }
        std::fs::write(tmp.path().join(other.as_str()), []).unwrap();
        let selection = Selection::root();
        for parent in ["", "data", "data/sets", "data/sets/000", "data/sets/063"] {
            std::fs::create_dir_all(tmp.path().join(parent)).unwrap();
            let present = parent.ends_with("063");
            if present {
                std::fs::write(tmp.path().join(last.as_str()), []).unwrap();
            }
            let mut query = CopyQuery::new(&store, &selection);
            let before = crate::state::test_support::snapshot().3;
            let mut found = Vec::new();
            query
                .visit(&source, oid, None, None, |path, _| {
                    found.push(path);
                    true
                })
                .unwrap();
            let visited = crate::state::test_support::snapshot().3 - before;
            assert!(visited < 160, "{visited} rows visited under {parent}");
            assert_eq!(found.last(), Some(&other));
            assert_eq!(found.contains(&last), present);
        }
    }
}
